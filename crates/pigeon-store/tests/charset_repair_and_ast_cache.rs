use std::fs;
use std::sync::Arc;

use chrono::{TimeZone, Utc};
use pigeon_core::email_ast::{EmailAst, EmailBlock, InlineSpan, InlineStyle};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, BodyCacheState, CalendarCapabilities, Collection,
    CollectionId, CollectionKind, EmailAddress, InboxFilterMode, Message, MessageId,
    ProviderCapabilities, ProviderKind, SystemRole, ThreadId,
};
use pigeon_store::blobs::BlobStore;
use pigeon_store::{
    IngestMessage, MailSyncBatch, MemoryCredentialVault, PimStore, StoreConfig, ThreadListQuery,
    parse_search_query,
};
use tempfile::tempdir;

#[test]
fn stale_v1_email_ast_blob_is_rejected_and_v2_round_trips() {
    let dir = tempdir().expect("tempdir");
    let blobs = BlobStore::new(dir.path().join("blobs")).expect("create blob store");
    let account_id = AccountId::new_v7();
    let message_id = MessageId::new_v7();

    let ast = EmailAst {
        calendar_banner: None,
        blocks: vec![EmailBlock::Paragraph {
            spans: vec![InlineSpan::Text {
                text: "안녕하세요.".to_string(),
                style: InlineStyle::default(),
            }],
        }],
        remote_image_urls: Vec::new(),
        cid_references: Vec::new(),
        stripped_tracker_count: 0,
        requires_webview_fallback: false,
        fallback_reasons: Vec::new(),
        novel_snippet: "안녕하세요.".to_string(),
        plain_search_text: "안녕하세요.".to_string(),
        sanitized_html: Some("<p>안녕하세요.</p>".to_string()),
    };

    let relpath = blobs
        .write_email_ast(account_id, message_id, &ast)
        .expect("write v2 ast");
    assert_eq!(blobs.read_email_ast(&relpath).expect("read v2 ast"), ast);

    let v1_json = serde_json::to_vec(&ast).expect("serialize v1");
    fs::write(blobs.resolve_path(&relpath).expect("resolve"), v1_json).expect("write v1");
    assert!(
        blobs.read_email_ast(&relpath).is_err(),
        "stale v1 EmailAst cache must be rejected so caller rebuilds from raw .eml.zst"
    );
}

#[test]
fn reopening_store_repairs_garbled_cp949_messages_threads_fts_and_ast() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("pim.sqlite3");
    let blobs_dir = dir.path().join("blobs");
    let config = StoreConfig::new(&db_path, &blobs_dir);

    let account_id = AccountId::new_v7();
    let inbox_id = CollectionId::new_v7();
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    let sent_at = Utc.with_ymd_and_hms(2026, 12, 24, 9, 0, 0).unwrap();

    let mut raw_eml = Vec::new();
    raw_eml.extend_from_slice(
        b"From: \xB9\xFC\xBA\xCE\xC3\xB3\xC5\xEB\xC7\xD5\xBF\xAC\xB1\xB8\xC1\xF6\xBF\xF8\xBD\xC3\xBD\xBA\xC5\xDB <iris-info@kistep.re.kr>\r\n",
    );
    raw_eml.extend_from_slice(b"To: Mingeon <me@example.com>\r\n");
    raw_eml.extend_from_slice(
        b"Subject: [\xB9\xFC\xBA\xCE\xC3\xB3\xC5\xEB\xC7\xD5\xBF\xAC\xB1\xB8\xC1\xF6\xBF\xF8\xBD\xC3\xBD\xBA\xC5\xDB] NST \xBF\xAC\xB1\xB8\xB0\xB3\xB9\xDF\r\n",
    );
    raw_eml.extend_from_slice(b"Message-ID: <iris-repair-1@kistep.re.kr>\r\n");
    raw_eml.extend_from_slice(b"MIME-Version: 1.0\r\n");
    raw_eml.extend_from_slice(b"Content-Type: text/html\r\n\r\n");
    raw_eml.extend_from_slice(
        b"<html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset=euc-kr\"></head><body><p>\xBE\xC8\xB3\xE7\xC7\xCF\xBC\xBC\xBF\xE4. \xB0\xFA\xC1\xA6 \xBE\xC8\xB3\xBB\xC0\xD4\xB4\xCF\xB4\xD9.</p></body></html>",
    );

    let stale_ast_relpath = {
        let store = PimStore::open(config.clone(), Arc::new(MemoryCredentialVault::new()))
            .expect("open initial store");
        store
            .upsert_account(&Account {
                id: account_id,
                provider: ProviderKind::ImapSmtpCalDav,
                primary_email: "me@example.com".to_string(),
                display_name: "Mingeon".to_string(),
                accent_color_hex: 0x0078D4,
                mail_sync_cursor: Default::default(),
                mail_capabilities: ProviderCapabilities::imap_smtp_default(),
                cal_capabilities: CalendarCapabilities::caldav_default(),
                settings: AccountSettings::default(),
                created_at: sent_at,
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

        let raw_blob = store
            .blobs()
            .write_raw_eml(account_id, &raw_eml)
            .expect("write raw cp949 eml");

        let stale_rel = format!("{account_id}/rendered/00/{message_id}.ast.json");
        let stale_path = store
            .blobs()
            .resolve_path(&stale_rel)
            .expect("resolve stale ast path");
        fs::create_dir_all(stale_path.parent().expect("parent")).expect("mkdir");
        fs::write(&stale_path, br#"{"blocks":[]}"#).expect("write stale v1 ast");

        let garbled_message = Message {
            id: message_id,
            thread_id,
            account_id,
            remote_id: "uid-1001".to_string(),
            rfc_message_id: Some("<iris-repair-1@kistep.re.kr>".to_string()),
            header_fingerprint: "fp-garbled".to_string(),
            orphaned_at: None,
            in_reply_to: None,
            references: Vec::new(),
            from: vec![EmailAddress::new(
                Some("\u{FFFD}ó\u{FFFD}u\u{FFFD}n\u{FFFD}ý"),
                "iris-info@kistep.re.kr",
            )],
            to: vec![EmailAddress::new(Some("Mingeon"), "me@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: "[\u{FFFD}ó\u{FFFD}u\u{FFFD}n\u{FFFD}ý] NST \u{FFFD}\u{FFFD}".to_string(),
            novel_snippet: "\u{FFFD}ȳ\u{FFFD}\u{FFFD}ϼ\u{FFFD}\u{FFFD}\u{FFFD}.".to_string(),
            plain_search_text: "\u{FFFD}ȳ\u{FFFD}\u{FFFD}ϼ\u{FFFD}\u{FFFD}\u{FFFD}.".to_string(),
            sent_at,
            received_at: sent_at,
            is_unread: true,
            is_starred: false,
            is_draft: false,
            is_optimistic_send: false,
            body_cache_state: BodyCacheState::BodyCached,
            sanitized_html_relpath: Some(stale_rel.clone()),
            quoted_html_relpath: None,
            raw_eml_relpath: Some(raw_blob.relpath),
        };

        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![IngestMessage {
                        message: garbled_message,
                        remote_thread_id: None,
                        collection_ids: vec![(inbox_id, Some(1001))],
                        attachments: Vec::new(),
                        invite_links: Vec::new(),
                    }],
                    ..MailSyncBatch::default()
                },
            )
            .expect("ingest garbled message");

        store.shutdown().expect("shutdown initial store");
        stale_rel
    };

    let reopened = PimStore::open(config.clone(), Arc::new(MemoryCredentialVault::new()))
        .expect("reopen store");

    let page = reopened
        .list_threads(&ThreadListQuery {
            account_id: Some(account_id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 10,
            cursor: None,
        })
        .expect("list threads");
    assert_eq!(page.items.len(), 1);
    let actual_thread_id = page.items[0].id;

    let detail = reopened
        .get_thread_detail(actual_thread_id)
        .expect("get thread detail")
        .expect("thread exists");
    assert_eq!(detail.messages.len(), 1);
    let repaired = &detail.messages[0];
    assert_eq!(repaired.subject, "[범부처통합연구지원시스템] NST 연구개발");
    assert_eq!(
        repaired.from[0].name.as_deref(),
        Some("범부처통합연구지원시스템")
    );
    assert!(repaired.novel_snippet.contains("안녕하세요."));
    assert!(repaired.plain_search_text.contains("과제 안내입니다."));
    assert!(!repaired.subject.contains('\u{FFFD}'));
    assert!(!repaired.novel_snippet.contains('\u{FFFD}'));

    assert_eq!(
        detail.thread.subject,
        "[범부처통합연구지원시스템] NST 연구개발"
    );
    assert!(detail.thread.snippet.contains("안녕하세요."));
    assert_eq!(
        detail.thread.participants_preview[0].name.as_deref(),
        Some("범부처통합연구지원시스템")
    );

    let repaired_ast_relpath = repaired
        .sanitized_html_relpath
        .as_deref()
        .expect("repaired ast relpath");
    assert_ne!(repaired_ast_relpath, stale_ast_relpath);
    let ast = reopened
        .blobs()
        .read_email_ast(repaired_ast_relpath)
        .expect("read repaired v2 ast");
    assert!(ast.novel_snippet.contains("안녕하세요."));
    assert!(!ast.plain_search_text.contains('\u{FFFD}'));

    let by_sender = reopened
        .search_threads(&parse_search_query("범부처통합연구지원시스템"), 10)
        .expect("search Korean sender");
    assert_eq!(by_sender.len(), 1);
    assert_eq!(by_sender[0].id, actual_thread_id);

    let by_body = reopened
        .search_threads(&parse_search_query("안녕하세요"), 10)
        .expect("search Korean body");
    assert_eq!(by_body.len(), 1);
    assert_eq!(by_body[0].id, actual_thread_id);

    reopened.shutdown().expect("shutdown reopened store");

    let reopened_again =
        PimStore::open(config, Arc::new(MemoryCredentialVault::new())).expect("reopen again");
    let detail_again = reopened_again
        .get_thread_detail(actual_thread_id)
        .expect("get thread detail again")
        .expect("thread exists");
    assert_eq!(
        detail_again.thread.subject,
        "[범부처통합연구지원시스템] NST 연구개발"
    );
    assert_eq!(
        reopened_again
            .get_meta("charset_repair_v2_done")
            .expect("get meta"),
        Some("1".to_string())
    );
    reopened_again.shutdown().expect("shutdown final store");
}

#[test]
fn startup_repair_skips_after_meta_marker_and_ast_rebuild_preserves_banner_and_deferred_cids() {
    use pigeon_core::email_ast::{
        CalendarInviteBanner, EmailBlock, EmailBodyInput, ImageSource, build_email_ast,
    };
    use pigeon_core::model::{
        AttachmentId, AttachmentMeta, CalendarCapabilities, FolderPath, ItipMethod, SyncCursor,
    };
    use std::collections::BTreeSet;

    let dir = tempfile::tempdir().expect("tempdir");
    let config = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));
    let account_id = AccountId::new_v7();
    let inbox_id = CollectionId::new_v7();
    let msg_id = MessageId::new_v7();
    let thread_id = ThreadId::new_v7();
    let sent_at = Utc.with_ymd_and_hms(2026, 12, 26, 9, 0, 0).unwrap();

    let banner = CalendarInviteBanner {
        ical_uid: "invite-1@example.test".to_string(),
        summary: "Quarterly Review".to_string(),
        start_utc: sent_at,
        end_utc: sent_at + chrono::Duration::hours(1),
        organizer: Some(EmailAddress::new(Some("Host"), "host@example.test")),
        location: Some("Room A".to_string()),
        conference_url: None,
        method: ItipMethod::Request,
        self_rsvp: None,
    };

    {
        let store =
            PimStore::open(config.clone(), Arc::new(MemoryCredentialVault::new())).expect("open");
        store
            .upsert_account(&Account {
                id: account_id,
                provider: ProviderKind::GoogleApi,
                primary_email: "me@example.test".to_string(),
                display_name: "Me".to_string(),
                accent_color_hex: 0x3b82f6,
                mail_sync_cursor: SyncCursor::None,
                mail_capabilities: ProviderCapabilities::google_api_default(),
                cal_capabilities: CalendarCapabilities::google_api_default(),
                settings: AccountSettings::default(),
                created_at: sent_at,
            })
            .expect("account");
        store
            .upsert_collection(&Collection {
                id: inbox_id,
                account_id,
                remote_id: "INBOX".to_string(),
                display_name: "Inbox".to_string(),
                kind: CollectionKind::GmailLabel,
                system_role: Some(SystemRole::Inbox),
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: FolderPath::default(),
            })
            .expect("collection");

        let body_only_eml = concat!(
            "From: host@example.test\r\n",
            "To: me@example.test\r\n",
            "Subject: Invite With Inline Logo\r\n",
            "Message-ID: <cid-banner@example.test>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: text/html; charset=UTF-8\r\n\r\n",
            "<p>See logo <img src=\"cid:logo123\" alt=\"Logo\"></p>"
        );
        let raw_blob = store
            .blobs()
            .write_raw_eml(account_id, body_only_eml.as_bytes())
            .expect("write raw eml");
        let known_cids: BTreeSet<String> = ["logo123".to_string()].into_iter().collect();
        let initial_ast = build_email_ast(&EmailBodyInput {
            html: Some("<p>See logo <img src=\"cid:logo123\" alt=\"Logo\"></p>"),
            plain_text: None,
            known_cids: &known_cids,
            calendar_banner: Some(banner.clone()),
        });
        let ast_rel = store
            .blobs()
            .write_email_ast(account_id, msg_id, &initial_ast)
            .expect("write ast");

        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![IngestMessage {
                        message: Message {
                            id: msg_id,
                            thread_id,
                            account_id,
                            remote_id: "gm-cid-1".to_string(),
                            rfc_message_id: Some("<cid-banner@example.test>".to_string()),
                            header_fingerprint: "fp-cid-1".to_string(),
                            in_reply_to: None,
                            references: Vec::new(),
                            from: vec![EmailAddress::new(Some("Host"), "host@example.test")],
                            to: vec![EmailAddress::new(Some("Me"), "me@example.test")],
                            cc: Vec::new(),
                            bcc: Vec::new(),
                            reply_to: Vec::new(),
                            subject: "Invite With Inline Logo".to_string(),
                            novel_snippet: "See logo".to_string(),
                            plain_search_text: "See logo".to_string(),
                            sent_at,
                            received_at: sent_at,
                            is_unread: true,
                            is_starred: false,
                            is_draft: false,
                            is_optimistic_send: false,
                            body_cache_state: BodyCacheState::BodyCached,
                            sanitized_html_relpath: Some(ast_rel),
                            quoted_html_relpath: None,
                            raw_eml_relpath: Some(raw_blob.relpath),
                            orphaned_at: None,
                        },
                        remote_thread_id: Some("thr-cid-1".to_string()),
                        collection_ids: vec![(inbox_id, None)],
                        attachments: vec![
                            AttachmentMeta {
                                id: AttachmentId::new_v7(),
                                message_id: msg_id,
                                thread_id,
                                remote_part_id: "gmail:gm-cid-1:att-logo".to_string(),
                                filename: "logo.png".to_string(),
                                mime_type: "image/png".to_string(),
                                byte_size: 128,
                                content_id: Some("logo123".to_string()),
                                is_inline: true,
                                is_calendar_invite: false,
                                sha256_hex: None,
                                local_cache_relpath: None,
                            },
                            AttachmentMeta {
                                id: AttachmentId::new_v7(),
                                message_id: msg_id,
                                thread_id,
                                remote_part_id: "gmail:gm-cid-1:att-pdf".to_string(),
                                filename: "report.pdf".to_string(),
                                mime_type: "application/pdf".to_string(),
                                byte_size: 4096,
                                content_id: None,
                                is_inline: false,
                                is_calendar_invite: false,
                                sha256_hex: None,
                                local_cache_relpath: None,
                            },
                        ],
                        invite_links: Vec::new(),
                    }],
                    ..MailSyncBatch::default()
                },
            )
            .expect("ingest");
        store.shutdown().expect("shutdown");
    }

    let reopened =
        PimStore::open(config.clone(), Arc::new(MemoryCredentialVault::new())).expect("reopen 1");
    assert_eq!(
        reopened
            .get_meta("charset_repair_v2_done")
            .expect("get meta"),
        Some("1".to_string())
    );

    let rebuilt = reopened.rebuild_email_ast_cache().expect("rebuild ast");
    assert_eq!(rebuilt, 1);

    let threads = reopened
        .list_threads(&ThreadListQuery {
            account_id: Some(account_id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 10,
            cursor: None,
        })
        .expect("threads");
    let detail = reopened
        .get_thread_detail(threads.items[0].id)
        .expect("detail")
        .expect("exists");
    assert_eq!(detail.attachments.len(), 2);
    let ast_rel = detail.messages[0]
        .sanitized_html_relpath
        .as_deref()
        .expect("ast relpath");
    let ast = reopened.blobs().read_email_ast(ast_rel).expect("read ast");
    assert_eq!(ast.calendar_banner, Some(banner));
    let has_available_cid = ast.blocks.iter().any(|b| {
        matches!(
            b,
            EmailBlock::Image {
                source: ImageSource::Cid {
                    content_id,
                    available: true
                },
                ..
            } if content_id == "logo123"
        )
    });
    assert!(
        has_available_cid,
        "rebuilt AST must keep deferred cid available: {:?}",
        ast.blocks
    );

    let marker_msg_id = MessageId::new_v7();
    let marker_raw = reopened
        .blobs()
        .write_raw_eml(
            account_id,
            b"From: a@example.test\r\nTo: me@example.test\r\nSubject: Clean Subject\r\nMessage-ID: <marker-skip@example.test>\r\n\r\nClean body",
        )
        .expect("raw");
    reopened
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![IngestMessage {
                    message: Message {
                        id: marker_msg_id,
                        thread_id: ThreadId::new_v7(),
                        account_id,
                        remote_id: "gm-skip-1".to_string(),
                        rfc_message_id: Some("<marker-skip@example.test>".to_string()),
                        header_fingerprint: "fp-skip-1".to_string(),
                        in_reply_to: None,
                        references: Vec::new(),
                        from: vec![EmailAddress::new(None::<String>, "a@example.test")],
                        to: vec![EmailAddress::new(None::<String>, "me@example.test")],
                        cc: Vec::new(),
                        bcc: Vec::new(),
                        reply_to: Vec::new(),
                        subject: "Literal \u{FFFD} stays untouched".to_string(),
                        novel_snippet: "Clean".to_string(),
                        plain_search_text: "Clean".to_string(),
                        sent_at,
                        received_at: sent_at,
                        is_unread: false,
                        is_starred: false,
                        is_draft: false,
                        is_optimistic_send: false,
                        body_cache_state: BodyCacheState::BodyCached,
                        sanitized_html_relpath: None,
                        quoted_html_relpath: None,
                        raw_eml_relpath: Some(marker_raw.relpath),
                        orphaned_at: None,
                    },
                    remote_thread_id: Some("thr-skip-1".to_string()),
                    collection_ids: vec![(inbox_id, None)],
                    attachments: Vec::new(),
                    invite_links: Vec::new(),
                }],
                ..MailSyncBatch::default()
            },
        )
        .expect("ingest marker check msg");
    reopened.shutdown().expect("shutdown 1");

    let reopened_after_marker =
        PimStore::open(config, Arc::new(MemoryCredentialVault::new())).expect("reopen 2");
    let skip_thread = reopened_after_marker
        .get_message_thread_id(marker_msg_id)
        .expect("tid")
        .expect("exists");
    let skip_detail = reopened_after_marker
        .get_thread_detail(skip_thread)
        .expect("detail")
        .expect("exists");
    assert_eq!(
        skip_detail.messages[0].subject, "Literal \u{FFFD} stays untouched",
        "startup repair must not rescan once charset_repair_v2_done is set"
    );
    reopened_after_marker.shutdown().expect("shutdown 2");
}

#[test]
fn startup_self_heal_repairs_false_inline_attachments_and_is_noop_on_second_open() {
    use pigeon_core::model::{
        AttachmentId, AttachmentMeta, CalendarCapabilities, FolderPath, SyncCursor,
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let config = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));
    let account_id = AccountId::new_v7();
    let inbox_id = CollectionId::new_v7();
    let sent_at = Utc.with_ymd_and_hms(2026, 12, 29, 9, 0, 0).unwrap();

    let xltx_msg_id = MessageId::new_v7();
    let xltx_thread_id = ThreadId::new_v7();
    let mixed_msg_id = MessageId::new_v7();
    let mixed_thread_id = ThreadId::new_v7();
    let sig_msg_id = MessageId::new_v7();
    let sig_thread_id = ThreadId::new_v7();

    {
        let store =
            PimStore::open(config.clone(), Arc::new(MemoryCredentialVault::new())).expect("open");
        store
            .upsert_account(&Account {
                id: account_id,
                provider: ProviderKind::GoogleApi,
                primary_email: "me@example.test".to_string(),
                display_name: "Me".to_string(),
                accent_color_hex: 0x3b82f6,
                mail_sync_cursor: SyncCursor::None,
                mail_capabilities: ProviderCapabilities::google_api_default(),
                cal_capabilities: CalendarCapabilities::google_api_default(),
                settings: AccountSettings::default(),
                created_at: sent_at,
            })
            .expect("account");
        store
            .upsert_collection(&Collection {
                id: inbox_id,
                account_id,
                remote_id: "INBOX".to_string(),
                display_name: "Inbox".to_string(),
                kind: CollectionKind::GmailLabel,
                system_role: Some(SystemRole::Inbox),
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: FolderPath::default(),
            })
            .expect("collection");

        let xltx_eml = concat!(
            "From: sender@example.test\r\n",
            "To: me@example.test\r\n",
            "Subject: [Archive/Files] 팁스 과제 구입품 라벨_A4 6칸.xltx\r\n",
            "Message-ID: <xltx-heal@example.test>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: text/html; charset=UTF-8\r\n\r\n",
            "<p>라벨 파일 첨부합니다.</p>"
        );
        let xltx_blob = store
            .blobs()
            .write_raw_eml(account_id, xltx_eml.as_bytes())
            .expect("write xltx eml");

        let mixed_eml = concat!(
            "From: sender@example.test\r\n",
            "To: me@example.test\r\n",
            "Subject: Logo and unreferenced photos\r\n",
            "Message-ID: <mixed-heal@example.test>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: text/html; charset=UTF-8\r\n\r\n",
            "<p>See logo <img src=\"cid:logo123\"></p>"
        );
        let mixed_blob = store
            .blobs()
            .write_raw_eml(account_id, mixed_eml.as_bytes())
            .expect("write mixed eml");

        let sig_eml = concat!(
            "From: sender@example.test\r\n",
            "To: me@example.test\r\n",
            "Subject: Signature only\r\n",
            "Message-ID: <sig-heal@example.test>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: text/html; charset=UTF-8\r\n\r\n",
            "<p>Best,<br><img src=\"cid:sig99\"></p>"
        );
        let sig_blob = store
            .blobs()
            .write_raw_eml(account_id, sig_eml.as_bytes())
            .expect("write sig eml");

        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![
                        IngestMessage {
                            message: Message {
                                id: xltx_msg_id,
                                thread_id: xltx_thread_id,
                                account_id,
                                remote_id: "gm-xltx-heal".to_string(),
                                rfc_message_id: Some("<xltx-heal@example.test>".to_string()),
                                header_fingerprint: "fp-xltx-heal".to_string(),
                                in_reply_to: None,
                                references: Vec::new(),
                                from: vec![EmailAddress::new(None::<String>, "sender@example.test")],
                                to: vec![EmailAddress::new(None::<String>, "me@example.test")],
                                cc: Vec::new(),
                                bcc: Vec::new(),
                                reply_to: Vec::new(),
                                subject: "[Archive/Files] 팁스 과제 구입품 라벨_A4 6칸.xltx"
                                    .to_string(),
                                novel_snippet: "라벨 파일 첨부합니다.".to_string(),
                                plain_search_text: "라벨 파일 첨부합니다.".to_string(),
                                sent_at,
                                received_at: sent_at,
                                is_unread: true,
                                is_starred: false,
                                is_draft: false,
                                is_optimistic_send: false,
                                body_cache_state: BodyCacheState::BodyCached,
                                sanitized_html_relpath: None,
                                quoted_html_relpath: None,
                                raw_eml_relpath: Some(xltx_blob.relpath),
                                orphaned_at: None,
                            },
                            remote_thread_id: Some("thr-xltx-heal".to_string()),
                            collection_ids: vec![(inbox_id, None)],
                            attachments: vec![AttachmentMeta {
                                id: AttachmentId::new_v7(),
                                message_id: xltx_msg_id,
                                thread_id: xltx_thread_id,
                                remote_part_id: "gmail:gm-xltx-heal:att-1".to_string(),
                                filename: "팁스 과제 구입품 라벨_A4 6칸.xltx".to_string(),
                                mime_type: "application/vnd.openxmlformats-officedocument.spreadsheetml.template".to_string(),
                                byte_size: 14320,
                                content_id: Some("f_my6zbqbu0".to_string()),
                                is_inline: true,
                                is_calendar_invite: false,
                                sha256_hex: None,
                                local_cache_relpath: None,
                            }],
                            invite_links: Vec::new(),
                        },
                        IngestMessage {
                            message: Message {
                                id: mixed_msg_id,
                                thread_id: mixed_thread_id,
                                account_id,
                                remote_id: "gm-mixed-heal".to_string(),
                                rfc_message_id: Some("<mixed-heal@example.test>".to_string()),
                                header_fingerprint: "fp-mixed-heal".to_string(),
                                in_reply_to: None,
                                references: Vec::new(),
                                from: vec![EmailAddress::new(None::<String>, "sender@example.test")],
                                to: vec![EmailAddress::new(None::<String>, "me@example.test")],
                                cc: Vec::new(),
                                bcc: Vec::new(),
                                reply_to: Vec::new(),
                                subject: "Logo and unreferenced photos".to_string(),
                                novel_snippet: "See logo".to_string(),
                                plain_search_text: "See logo".to_string(),
                                sent_at,
                                received_at: sent_at,
                                is_unread: true,
                                is_starred: false,
                                is_draft: false,
                                is_optimistic_send: false,
                                body_cache_state: BodyCacheState::BodyCached,
                                sanitized_html_relpath: None,
                                quoted_html_relpath: None,
                                raw_eml_relpath: Some(mixed_blob.relpath),
                                orphaned_at: None,
                            },
                            remote_thread_id: Some("thr-mixed-heal".to_string()),
                            collection_ids: vec![(inbox_id, None)],
                            attachments: vec![
                                AttachmentMeta {
                                    id: AttachmentId::new_v7(),
                                    message_id: mixed_msg_id,
                                    thread_id: mixed_thread_id,
                                    remote_part_id: "gmail:gm-mixed-heal:att-logo".to_string(),
                                    filename: "logo.png".to_string(),
                                    mime_type: "image/png".to_string(),
                                    byte_size: 512,
                                    content_id: Some("logo123".to_string()),
                                    is_inline: true,
                                    is_calendar_invite: false,
                                    sha256_hex: None,
                                    local_cache_relpath: None,
                                },
                                AttachmentMeta {
                                    id: AttachmentId::new_v7(),
                                    message_id: mixed_msg_id,
                                    thread_id: mixed_thread_id,
                                    remote_part_id: "gmail:gm-mixed-heal:att-photo".to_string(),
                                    filename: "photo.jpg".to_string(),
                                    mime_type: "image/jpeg".to_string(),
                                    byte_size: 8192,
                                    content_id: Some("f_photo1".to_string()),
                                    is_inline: true,
                                    is_calendar_invite: false,
                                    sha256_hex: None,
                                    local_cache_relpath: None,
                                },
                                AttachmentMeta {
                                    id: AttachmentId::new_v7(),
                                    message_id: mixed_msg_id,
                                    thread_id: mixed_thread_id,
                                    remote_part_id: "gmail:gm-mixed-heal:att-apple".to_string(),
                                    filename: "apple_shot.png".to_string(),
                                    mime_type: "image/png".to_string(),
                                    byte_size: 2048,
                                    content_id: None,
                                    is_inline: true,
                                    is_calendar_invite: false,
                                    sha256_hex: None,
                                    local_cache_relpath: None,
                                },
                            ],
                            invite_links: Vec::new(),
                        },
                        IngestMessage {
                            message: Message {
                                id: sig_msg_id,
                                thread_id: sig_thread_id,
                                account_id,
                                remote_id: "gm-sig-heal".to_string(),
                                rfc_message_id: Some("<sig-heal@example.test>".to_string()),
                                header_fingerprint: "fp-sig-heal".to_string(),
                                in_reply_to: None,
                                references: Vec::new(),
                                from: vec![EmailAddress::new(None::<String>, "sender@example.test")],
                                to: vec![EmailAddress::new(None::<String>, "me@example.test")],
                                cc: Vec::new(),
                                bcc: Vec::new(),
                                reply_to: Vec::new(),
                                subject: "Signature only".to_string(),
                                novel_snippet: "Best".to_string(),
                                plain_search_text: "Best".to_string(),
                                sent_at,
                                received_at: sent_at,
                                is_unread: false,
                                is_starred: false,
                                is_draft: false,
                                is_optimistic_send: false,
                                body_cache_state: BodyCacheState::BodyCached,
                                sanitized_html_relpath: None,
                                quoted_html_relpath: None,
                                raw_eml_relpath: Some(sig_blob.relpath),
                                orphaned_at: None,
                            },
                            remote_thread_id: Some("thr-sig-heal".to_string()),
                            collection_ids: vec![(inbox_id, None)],
                            attachments: vec![AttachmentMeta {
                                id: AttachmentId::new_v7(),
                                message_id: sig_msg_id,
                                thread_id: sig_thread_id,
                                remote_part_id: "gmail:gm-sig-heal:att-sig".to_string(),
                                filename: "sig.png".to_string(),
                                mime_type: "image/png".to_string(),
                                byte_size: 256,
                                content_id: Some("sig99".to_string()),
                                is_inline: true,
                                is_calendar_invite: false,
                                sha256_hex: None,
                                local_cache_relpath: None,
                            }],
                            invite_links: Vec::new(),
                        },
                    ],
                    ..MailSyncBatch::default()
                },
            )
            .expect("seed misclassified inline rows");

        let seeded = store
            .list_threads(&ThreadListQuery {
                account_id: Some(account_id),
                filter_mode: InboxFilterMode::ActiveOnly,
                limit: 10,
                cursor: None,
            })
            .expect("list seeded");
        assert!(seeded.items.iter().all(|t| !t.has_attachments));
        store.shutdown().expect("shutdown seeded");
    }

    let reopened =
        PimStore::open(config.clone(), Arc::new(MemoryCredentialVault::new())).expect("reopen 1");
    let xltx_tid = reopened
        .get_message_thread_id(xltx_msg_id)
        .expect("xltx tid")
        .expect("exists");
    let mixed_tid = reopened
        .get_message_thread_id(mixed_msg_id)
        .expect("mixed tid")
        .expect("exists");
    let sig_tid = reopened
        .get_message_thread_id(sig_msg_id)
        .expect("sig tid")
        .expect("exists");

    let xltx_detail = reopened
        .get_thread_detail(xltx_tid)
        .expect("xltx detail")
        .expect("exists");
    assert!(xltx_detail.thread.has_attachments);
    assert!(!xltx_detail.attachments[0].is_inline);

    let mixed_detail = reopened
        .get_thread_detail(mixed_tid)
        .expect("mixed detail")
        .expect("exists");
    assert!(mixed_detail.thread.has_attachments);
    assert!(
        mixed_detail
            .attachments
            .iter()
            .find(|a| a.filename == "logo.png")
            .expect("logo")
            .is_inline
    );
    assert!(
        !mixed_detail
            .attachments
            .iter()
            .find(|a| a.filename == "photo.jpg")
            .expect("photo")
            .is_inline
    );
    assert!(
        !mixed_detail
            .attachments
            .iter()
            .find(|a| a.filename == "apple_shot.png")
            .expect("apple_shot")
            .is_inline
    );

    let sig_detail = reopened
        .get_thread_detail(sig_tid)
        .expect("sig detail")
        .expect("exists");
    assert!(!sig_detail.thread.has_attachments);
    assert!(sig_detail.attachments[0].is_inline);

    let watermark_after_first = reopened
        .get_meta("inline_image_repair_v1_max_rowid")
        .expect("meta");
    assert!(watermark_after_first.is_some());
    reopened.shutdown().expect("shutdown 1");

    let change_counter_before: i64 = {
        let conn = rusqlite::Connection::open(&config.db_path).expect("raw sqlite");
        let bytes = std::fs::read(&config.db_path).expect("read db header");
        drop(conn);
        i64::from(u32::from_be_bytes([
            bytes[24], bytes[25], bytes[26], bytes[27],
        ]))
    };

    let reopened_again =
        PimStore::open(config.clone(), Arc::new(MemoryCredentialVault::new())).expect("reopen 2");
    assert_eq!(
        reopened_again
            .get_meta("inline_image_repair_v1_max_rowid")
            .expect("meta 2"),
        watermark_after_first
    );
    reopened_again.shutdown().expect("shutdown 2");

    let change_counter_after: i64 = {
        let bytes = std::fs::read(&config.db_path).expect("read db header 2");
        i64::from(u32::from_be_bytes([
            bytes[24], bytes[25], bytes[26], bytes[27],
        ]))
    };
    assert_eq!(
        change_counter_after, change_counter_before,
        "second open must perform zero SQLite writes when already clean"
    );
}

#[test]
fn non_inline_calendar_ics_sets_thread_has_attachments_and_heals_stale_flag() {
    use pigeon_core::model::{AttachmentId, AttachmentMeta, FolderPath, SyncCursor};

    let dir = tempdir().expect("tempdir");
    let config = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));

    let account_id = AccountId::new_v7();
    let inbox_id = CollectionId::new_v7();
    let attached_ics_thread_id = ThreadId::new_v7();
    let attached_ics_msg_id = MessageId::new_v7();
    let inline_ics_thread_id = ThreadId::new_v7();
    let inline_ics_msg_id = MessageId::new_v7();
    let sent_at = Utc.with_ymd_and_hms(2026, 12, 29, 10, 0, 0).unwrap();

    let attached_ics = AttachmentMeta {
        id: AttachmentId::new_v7(),
        message_id: attached_ics_msg_id,
        thread_id: attached_ics_thread_id,
        remote_part_id: "gmail:gm-ics-attached:att-ics".to_string(),
        filename: "meeting.ics".to_string(),
        mime_type: "text/calendar".to_string(),
        byte_size: 512,
        content_id: None,
        is_inline: false,
        is_calendar_invite: true,
        sha256_hex: None,
        local_cache_relpath: None,
    };

    let (attached_tid, inline_tid) = {
        let store =
            PimStore::open(config.clone(), Arc::new(MemoryCredentialVault::new())).expect("open");
        store
            .upsert_account(&Account {
                id: account_id,
                provider: ProviderKind::GoogleApi,
                primary_email: "me@example.com".to_string(),
                display_name: "Me".to_string(),
                accent_color_hex: 0x3b82f6,
                mail_sync_cursor: SyncCursor::None,
                mail_capabilities: ProviderCapabilities::google_api_default(),
                cal_capabilities: CalendarCapabilities::google_api_default(),
                settings: AccountSettings::default(),
                created_at: sent_at,
            })
            .expect("upsert account");
        store
            .upsert_collection(&Collection {
                id: inbox_id,
                account_id,
                remote_id: "INBOX".to_string(),
                display_name: "Inbox".to_string(),
                kind: CollectionKind::GmailLabel,
                system_role: Some(SystemRole::Inbox),
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: FolderPath::default(),
            })
            .expect("upsert collection");
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: vec![
                        IngestMessage {
                            message: Message {
                                id: attached_ics_msg_id,
                                account_id,
                                thread_id: attached_ics_thread_id,
                                rfc_message_id: Some("<ics-attached@example.com>".to_string()),
                                header_fingerprint: "fp-ics-attached".to_string(),
                                remote_id: "gm-ics-attached".to_string(),
                                in_reply_to: None,
                                references: Vec::new(),
                                from: vec![EmailAddress::new(None::<String>, "host@example.com")],
                                to: vec![EmailAddress::new(None::<String>, "me@example.com")],
                                cc: Vec::new(),
                                bcc: Vec::new(),
                                reply_to: Vec::new(),
                                subject: "Attached ICS invite".to_string(),
                                novel_snippet: "See attached meeting.ics".to_string(),
                                plain_search_text: "See attached meeting.ics".to_string(),
                                sent_at,
                                received_at: sent_at,
                                is_unread: true,
                                is_starred: false,
                                is_draft: false,
                                is_optimistic_send: false,
                                body_cache_state: BodyCacheState::HeadersOnly,
                                sanitized_html_relpath: None,
                                quoted_html_relpath: None,
                                raw_eml_relpath: None,
                                orphaned_at: None,
                            },
                            remote_thread_id: Some("thr-ics-attached".to_string()),
                            collection_ids: vec![(inbox_id, None)],
                            attachments: vec![attached_ics.clone()],
                            invite_links: Vec::new(),
                        },
                        IngestMessage {
                            message: Message {
                                id: inline_ics_msg_id,
                                account_id,
                                thread_id: inline_ics_thread_id,
                                rfc_message_id: Some("<ics-inline@example.com>".to_string()),
                                header_fingerprint: "fp-ics-inline".to_string(),
                                remote_id: "gm-ics-inline".to_string(),
                                in_reply_to: None,
                                references: Vec::new(),
                                from: vec![EmailAddress::new(None::<String>, "host@example.com")],
                                to: vec![EmailAddress::new(None::<String>, "me@example.com")],
                                cc: Vec::new(),
                                bcc: Vec::new(),
                                reply_to: Vec::new(),
                                subject: "Inline ICS invite".to_string(),
                                novel_snippet: "Inline invite".to_string(),
                                plain_search_text: "Inline invite".to_string(),
                                sent_at,
                                received_at: sent_at,
                                is_unread: false,
                                is_starred: false,
                                is_draft: false,
                                is_optimistic_send: false,
                                body_cache_state: BodyCacheState::HeadersOnly,
                                sanitized_html_relpath: None,
                                quoted_html_relpath: None,
                                raw_eml_relpath: None,
                                orphaned_at: None,
                            },
                            remote_thread_id: Some("thr-ics-inline".to_string()),
                            collection_ids: vec![(inbox_id, None)],
                            attachments: vec![AttachmentMeta {
                                id: AttachmentId::new_v7(),
                                message_id: inline_ics_msg_id,
                                thread_id: inline_ics_thread_id,
                                remote_part_id: "gmail:gm-ics-inline:att-ics".to_string(),
                                filename: "invite.ics".to_string(),
                                mime_type: "text/calendar".to_string(),
                                byte_size: 256,
                                content_id: None,
                                is_inline: true,
                                is_calendar_invite: true,
                                sha256_hex: None,
                                local_cache_relpath: None,
                            }],
                            invite_links: Vec::new(),
                        },
                    ],
                    ..MailSyncBatch::default()
                },
            )
            .expect("ingest calendar attachment messages");

        let attached_tid = store
            .get_message_thread_id(attached_ics_msg_id)
            .expect("attached tid")
            .expect("exists");
        let inline_tid = store
            .get_message_thread_id(inline_ics_msg_id)
            .expect("inline tid")
            .expect("exists");

        let attached_detail = store
            .get_thread_detail(attached_tid)
            .expect("attached detail")
            .expect("exists");
        assert!(attached_detail.thread.has_attachments);

        let inline_detail = store
            .get_thread_detail(inline_tid)
            .expect("inline detail")
            .expect("exists");
        assert!(!inline_detail.thread.has_attachments);

        let mut search_query = parse_search_query("has:attachment");
        search_query.account_id = Some(account_id);
        let matches = store.search_threads(&search_query, 10).expect("search");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].id, attached_tid);

        store
            .replace_message_attachments(attached_ics_msg_id, vec![attached_ics])
            .expect("replace message attachments");
        let after_replace = store
            .get_thread_detail(attached_tid)
            .expect("detail after replace")
            .expect("exists");
        assert!(after_replace.thread.has_attachments);

        store.shutdown().expect("shutdown initial");
        (attached_tid, inline_tid)
    };

    {
        let conn = rusqlite::Connection::open(&config.db_path).expect("raw sqlite");
        conn.execute(
            "UPDATE threads SET has_attachments = 0 WHERE id = ?1",
            [attached_tid.to_string()],
        )
        .expect("simulate stale has_attachments=0");
    }

    let reopened =
        PimStore::open(config, Arc::new(MemoryCredentialVault::new())).expect("reopen heals");
    let healed_attached = reopened
        .get_thread_detail(attached_tid)
        .expect("healed attached detail")
        .expect("exists");
    assert!(healed_attached.thread.has_attachments);

    let untouched_inline = reopened
        .get_thread_detail(inline_tid)
        .expect("untouched inline detail")
        .expect("exists");
    assert!(!untouched_inline.thread.has_attachments);
    assert!(untouched_inline.attachments[0].is_inline);
    reopened.shutdown().expect("shutdown reopened");
}

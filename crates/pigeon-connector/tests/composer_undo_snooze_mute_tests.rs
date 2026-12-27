use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use pigeon_connector::PimStoreMailAdapter;
use pigeon_connector::coordinator::{AccountCoordinator, CoordinatorConfig};
use pigeon_connector::driver::{AccountSyncDriver, RemoteMutation};
use pigeon_connector::fake::FakeMailConnector;
use pigeon_core::markdown_mime::{ComposeMode, MarkdownComposeRequest, compile_markdown_to_mime};
use pigeon_core::mime::{OutgoingMessageDraft, build_rfc5322_message};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, CalendarCapabilities, Collection, CollectionId,
    CollectionKind, EmailAddress, HydratedPayload, ProviderCapabilities, ProviderKind, SyncCursor,
    SystemRole, ThreadId,
};
use pigeon_store::{
    DraftSaveRequest, MemoryCredentialVault, PimStore, SendHoldRequest, StoreConfig,
};
use tempfile::TempDir;

struct FakeRemote {
    mutations: Arc<RwLock<Vec<RemoteMutation>>>,
    inbound: Arc<RwLock<Vec<HydratedPayload>>>,
}

impl FakeRemote {
    fn count(&self, matches: impl Fn(&RemoteMutation) -> bool) -> usize {
        self.mutations
            .read()
            .expect("mutation log")
            .iter()
            .filter(|mutation| matches(mutation))
            .count()
    }

    fn deliver(&self, remote_id: &str, thread_id: &str, raw_rfc5322: Vec<u8>) {
        self.inbound
            .write()
            .expect("inbound")
            .push(HydratedPayload {
                remote_id: remote_id.to_string(),
                remote_thread_id: Some(thread_id.to_string()),
                collection_remote_ids: vec!["INBOX".to_string()],
                is_unread: true,
                is_starred: false,
                is_draft: false,
                raw_rfc5322: Some(raw_rfc5322),
                raw_headers: None,
                snippet: None,
                internal_date: None,
                deferred_attachments: Vec::new(),
            });
    }
}

fn is_send(mutation: &RemoteMutation) -> bool {
    matches!(mutation, RemoteMutation::SendMessage { .. })
}

async fn setup_store_and_coordinator(
    initial_cursor: SyncCursor,
) -> (
    TempDir,
    PimStore,
    AccountId,
    CollectionId,
    pigeon_connector::coordinator::CoordinatorHandle,
    tokio::task::JoinHandle<()>,
    async_channel::Receiver<pigeon_core::model::DirtyEvent>,
    FakeRemote,
) {
    let dir = TempDir::new().expect("tempdir");
    let config = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));
    let store = PimStore::open(config, Arc::new(MemoryCredentialVault::new())).expect("open store");

    let account_id = AccountId::new_v7();
    let inbox_id = CollectionId::new_v7();
    let sent_id = CollectionId::new_v7();
    let drafts_id = CollectionId::new_v7();

    store
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: "me@acme.dev".to_string(),
            display_name: "Me".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: initial_cursor,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        })
        .expect("upsert account");

    for (id, remote_id, name, role) in [
        (inbox_id, "INBOX", "Inbox", SystemRole::Inbox),
        (sent_id, "SENT", "Sent", SystemRole::Sent),
        (drafts_id, "DRAFT", "Drafts", SystemRole::Drafts),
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
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: Default::default(),
            })
            .expect("upsert collection");
    }

    let fake = FakeMailConnector::seeded_default("me@acme.dev");
    let remote = FakeRemote {
        mutations: fake.applied_mutations_handle(),
        inbound: fake.inbound_handle(),
    };
    let driver: Box<dyn AccountSyncDriver> = Box::new(fake);
    let mail_store = Arc::new(PimStoreMailAdapter::new(store.clone()));
    let (dirty_tx, dirty_rx) = async_channel::unbounded();

    let coord_cfg = CoordinatorConfig {
        focused_poll_interval: Duration::from_secs(3600),
        background_ac_poll_interval: Duration::from_secs(3600),
        battery_poll_interval: Duration::from_secs(3600),
        ..CoordinatorConfig::default()
    };

    let (handle, join) =
        AccountCoordinator::spawn(account_id, driver, mail_store, dirty_tx, coord_cfg);

    (
        dir, store, account_id, inbox_id, handle, join, dirty_rx, remote,
    )
}

async fn wait_for_outbox_empty(store: &PimStore, account_id: AccountId) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if store
            .list_pending_mail_outbox(account_id)
            .expect("list outbox")
            .is_empty()
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for outbox to drain"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_sync_idle(
    rx: &async_channel::Receiver<pigeon_core::model::DirtyEvent>,
    account_id: AccountId,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut saw_syncing = false;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for SyncState::Idle"
        );
        let evt = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("dirty event timeout")
            .expect("dirty channel closed");
        if let pigeon_core::model::DirtyEvent::SyncStatusChanged {
            account_id: aid,
            state,
        } = evt
            && aid == account_id
        {
            match state {
                pigeon_core::model::SyncState::Syncing { .. } => saw_syncing = true,
                pigeon_core::model::SyncState::Idle if saw_syncing => return,
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn undo_send_cancel_before_hold_expiry_never_transmits() {
    let (_dir, store, account_id, _inbox_id, handle, join, _dirty_rx, remote) =
        setup_store_and_coordinator(SyncCursor::None).await;

    let compiled = compile_markdown_to_mime(&MarkdownComposeRequest {
        mode: ComposeMode::New,
        message_id: Some("<undo-cancel-1@gpui-mail.acme.dev>".to_string()),
        from: EmailAddress::new(Some("Me"), "me@acme.dev"),
        to: vec![EmailAddress::new(Some("Alice"), "alice@acme.dev")],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "Oops wrong recipient".to_string(),
        date: Some(Utc::now()),
        in_reply_to: None,
        references: Vec::new(),
        markdown_body: "Cancel before sending!".to_string(),
        html_body: None,
        signature_html: None,
        quoted_context: None,
        inline_resources: Vec::new(),
        attachments: Vec::new(),
    })
    .expect("compile");

    let blob = store
        .blobs()
        .write_raw_eml(account_id, &compiled.raw_rfc5322)
        .expect("write blob");

    let outcome = store
        .enqueue_send_with_hold(SendHoldRequest {
            account_id,
            thread_id: None,
            from: EmailAddress::new(Some("Me"), "me@acme.dev"),
            to: vec![EmailAddress::new(Some("Alice"), "alice@acme.dev")],
            subject: "Oops wrong recipient".to_string(),
            snippet: "Cancel before sending!".to_string(),
            rfc_message_id: compiled.rfc_message_id,
            raw_eml_relpath: blob.relpath,
            associated_remote_draft_id: None,
            hold_duration_secs: 15,
            now: Utc::now(),
        })
        .expect("enqueue send hold");

    assert!(store.has_pending_hold_sends().expect("has holds"));
    handle.flush_outbox().await.expect("flush while held");
    tokio::time::sleep(Duration::from_millis(40)).await;

    assert!(
        store
            .cancel_undo_send(outcome.mutation_id)
            .expect("cancel undo send"),
        "cancel within hold window must succeed"
    );
    assert!(!store.has_pending_hold_sends().expect("no holds"));
    assert!(
        store
            .list_pending_mail_outbox(account_id)
            .expect("outbox")
            .is_empty()
    );

    assert_eq!(remote.count(is_send), 0);

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn undo_send_hold_expiration_and_quit_flush_transmit_once_and_update_frecency() {
    let (_dir, store, account_id, _inbox_id, handle, join, _dirty_rx, remote) =
        setup_store_and_coordinator(SyncCursor::None).await;

    let compiled = compile_markdown_to_mime(&MarkdownComposeRequest {
        mode: ComposeMode::New,
        message_id: Some("<quit-flush-1@gpui-mail.acme.dev>".to_string()),
        from: EmailAddress::new(Some("Me"), "me@acme.dev"),
        to: vec![EmailAddress::new(Some("김지수"), "jisu@acme.dev")],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "Flush on Quit".to_string(),
        date: Some(Utc::now()),
        in_reply_to: None,
        references: Vec::new(),
        markdown_body: "안녕하세요! 종료 전 즉시 전송 테스트입니다.".to_string(),
        html_body: None,
        signature_html: None,
        quoted_context: None,
        inline_resources: Vec::new(),
        attachments: Vec::new(),
    })
    .expect("compile");

    let blob = store
        .blobs()
        .write_raw_eml(account_id, &compiled.raw_rfc5322)
        .expect("write blob");

    store
        .enqueue_send_with_hold(SendHoldRequest {
            account_id,
            thread_id: None,
            from: EmailAddress::new(Some("Me"), "me@acme.dev"),
            to: vec![EmailAddress::new(Some("김지수"), "jisu@acme.dev")],
            subject: "Flush on Quit".to_string(),
            snippet: "안녕하세요! 종료 전 즉시 전송 테스트입니다.".to_string(),
            rfc_message_id: compiled.rfc_message_id,
            raw_eml_relpath: blob.relpath,
            associated_remote_draft_id: None,
            hold_duration_secs: 30,
            now: Utc::now(),
        })
        .expect("enqueue hold");

    assert!(store.has_pending_hold_sends().expect("pending hold exists"));

    // Cmd+Q flush promotes pending_hold immediately and transmits before shutdown.
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush all holds and drain");

    assert!(
        !store.has_pending_hold_sends().expect("no pending holds"),
        "all holds must be cleared after flush"
    );
    assert!(
        store
            .list_pending_mail_outbox(account_id)
            .expect("outbox")
            .is_empty()
    );

    let contacts = store
        .search_contacts_frecency("jisu", 5)
        .expect("frecency query");
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].email, "jisu@acme.dev");
    assert_eq!(contacts[0].sent_count, 1);

    assert_eq!(remote.count(is_send), 1);

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn drafts_create_update_and_delete_sync_roundtrip() {
    let (_dir, store, account_id, _inbox_id, handle, join, _dirty_rx, remote) =
        setup_store_and_coordinator(SyncCursor::None).await;

    let raw_v1 = b"From: me@acme.dev\r\nTo: alice@acme.dev\r\nSubject: Draft v1\r\n\r\nFirst draft";
    let blob_v1 = store
        .blobs()
        .write_raw_eml(account_id, raw_v1)
        .expect("blob");
    let saved_v1 = store
        .save_draft(DraftSaveRequest {
            account_id,
            draft_message_id: None,
            thread_id: None,
            remote_draft_id: None,
            from: EmailAddress::new(Some("Me"), "me@acme.dev"),
            to: vec![EmailAddress::new(Some("Alice"), "alice@acme.dev")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Draft v1".to_string(),
            snippet: "First draft".to_string(),
            raw_eml_relpath: blob_v1.relpath,
            now: Utc::now(),
        })
        .expect("save draft v1");

    handle.flush_outbox().await.expect("flush create");
    wait_for_outbox_empty(&store, account_id).await;

    let raw_v2 =
        b"From: me@acme.dev\r\nTo: alice@acme.dev\r\nSubject: Draft v2\r\n\r\nUpdated draft";
    let blob_v2 = store
        .blobs()
        .write_raw_eml(account_id, raw_v2)
        .expect("blob");
    store
        .save_draft(DraftSaveRequest {
            account_id,
            draft_message_id: Some(saved_v1.draft_message_id),
            thread_id: Some(saved_v1.thread_id),
            remote_draft_id: None,
            from: EmailAddress::new(Some("Me"), "me@acme.dev"),
            to: vec![EmailAddress::new(Some("Alice"), "alice@acme.dev")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Draft v2".to_string(),
            snippet: "Updated draft".to_string(),
            raw_eml_relpath: blob_v2.relpath,
            now: Utc::now(),
        })
        .expect("save draft v2");

    handle.flush_outbox().await.expect("flush update");
    wait_for_outbox_empty(&store, account_id).await;

    store
        .delete_draft(account_id, saved_v1.draft_message_id, None)
        .expect("delete draft");
    handle.flush_outbox().await.expect("flush delete");
    wait_for_outbox_empty(&store, account_id).await;

    let drafts: Vec<(&str, Option<String>)> = remote
        .mutations
        .read()
        .expect("mutation log")
        .iter()
        .filter_map(|mutation| match mutation {
            RemoteMutation::UpsertDraft {
                remote_draft_id, ..
            } => Some(("upsert", remote_draft_id.clone())),
            RemoteMutation::DeleteDraft { remote_draft_id } => {
                Some(("delete", Some(remote_draft_id.clone())))
            }
            _ => None,
        })
        .collect();
    let created_id = Some("fake-draft-101".to_string());
    assert_eq!(
        drafts,
        [
            ("upsert", None),
            ("upsert", created_id.clone()),
            ("delete", created_id),
        ],
        "the update and the delete target the draft the server created"
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn coordinator_wakes_due_snooze_and_restores_the_server_inbox() {
    let (_dir, store, account_id, inbox_id, handle, join, dirty_rx, remote) =
        setup_store_and_coordinator(SyncCursor::None).await;

    let thread_id = ThreadId::new_v7();
    let now = Utc::now();
    store
        .apply_mail_sync_batch(
            account_id,
            pigeon_store::MailSyncBatch {
                upserted_messages: vec![pigeon_store::IngestMessage {
                    message: pigeon_core::model::Message {
                        id: pigeon_core::model::MessageId::new_v7(),
                        thread_id,
                        account_id,
                        remote_id: "gm_m_snooze".to_string(),
                        rfc_message_id: Some("<snooze@acme.dev>".to_string()),
                        header_fingerprint: "fp-snooze".to_string(),
                        orphaned_at: None,
                        in_reply_to: None,
                        references: Vec::new(),
                        from: vec![EmailAddress::new(Some("Alice"), "alice@acme.dev")],
                        to: vec![EmailAddress::new(Some("Me"), "me@acme.dev")],
                        cc: Vec::new(),
                        bcc: Vec::new(),
                        reply_to: Vec::new(),
                        subject: "Snooze Wake Test".to_string(),
                        novel_snippet: "Follow up later".to_string(),
                        plain_search_text: "Follow up later".to_string(),
                        sent_at: now - ChronoDuration::minutes(10),
                        received_at: now - ChronoDuration::minutes(10),
                        is_unread: false,
                        is_starred: false,
                        is_draft: false,
                        is_optimistic_send: false,
                        body_cache_state: pigeon_core::model::BodyCacheState::BodyCached,
                        sanitized_html_relpath: None,
                        quoted_html_relpath: None,
                        raw_eml_relpath: None,
                    },
                    remote_thread_id: Some("gm_th_snooze".to_string()),
                    collection_ids: vec![(inbox_id, None)],
                    attachments: Vec::new(),
                    invite_links: Vec::new(),
                }],
                ..Default::default()
            },
        )
        .expect("seed thread");

    // Snooze with a wake timestamp already due so coordinator wakes it immediately on flush.
    let wake_at = now - ChronoDuration::seconds(1);
    store
        .snooze_thread(
            account_id,
            thread_id,
            wake_at,
            vec![inbox_id],
            now - ChronoDuration::minutes(5),
        )
        .expect("snooze thread");
    assert!(
        !store
            .get_thread_summary(thread_id)
            .unwrap()
            .unwrap()
            .in_inbox
    );

    handle.flush_outbox().await.expect("flush wakes due snooze");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for snooze wake");
        let evt = tokio::time::timeout(remaining, dirty_rx.recv())
            .await
            .expect("dirty event timeout")
            .expect("dirty channel closed");
        if matches!(
            evt,
            pigeon_core::model::DirtyEvent::SnoozesEnded { ref thread_ids, .. }
            if thread_ids.contains(&thread_id)
        ) {
            break;
        }
    }
    wait_for_outbox_empty(&store, account_id).await;

    let woke = store
        .get_thread_summary(thread_id)
        .expect("get")
        .expect("exists");
    assert!(woke.in_inbox);
    assert_eq!(woke.snoozed_until, None);

    assert_eq!(
        remote.count(|mutation| matches!(
            mutation,
            RemoteMutation::MoveThreads { add_collection_remote_ids, .. }
                if add_collection_remote_ids.iter().any(|id| id == "INBOX")
        ) || matches!(
            mutation,
            RemoteMutation::SetThreadsDone { is_done: false, .. }
        )),
        1,
        "waking moves the thread back to the server inbox once"
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn muted_thread_suppresses_group_reply_but_allows_direct_sole_to_reply() {
    let (_dir, store, account_id, inbox_id, handle, join, dirty_rx, remote) =
        setup_store_and_coordinator(SyncCursor::Imap {
            folders: BTreeMap::new(),
        })
        .await;

    let thread_id = ThreadId::new_v7();
    let now = Utc::now();
    store
        .apply_mail_sync_batch(
            account_id,
            pigeon_store::MailSyncBatch {
                upserted_messages: vec![pigeon_store::IngestMessage {
                    message: pigeon_core::model::Message {
                        id: pigeon_core::model::MessageId::new_v7(),
                        thread_id,
                        account_id,
                        remote_id: "gm_m_root".to_string(),
                        rfc_message_id: Some("<root-mute@acme.dev>".to_string()),
                        header_fingerprint: "fp-mute-root".to_string(),
                        orphaned_at: None,
                        in_reply_to: None,
                        references: Vec::new(),
                        from: vec![EmailAddress::new(Some("Alice"), "alice@acme.dev")],
                        to: vec![EmailAddress::new(Some("Team"), "team@acme.dev")],
                        cc: vec![EmailAddress::new(Some("Me"), "me@acme.dev")],
                        bcc: Vec::new(),
                        reply_to: Vec::new(),
                        subject: "Noisy Thread".to_string(),
                        novel_snippet: "Initial group email".to_string(),
                        plain_search_text: "Initial group email".to_string(),
                        sent_at: now - ChronoDuration::hours(1),
                        received_at: now - ChronoDuration::hours(1),
                        is_unread: false,
                        is_starred: false,
                        is_draft: false,
                        is_optimistic_send: false,
                        body_cache_state: pigeon_core::model::BodyCacheState::BodyCached,
                        sanitized_html_relpath: None,
                        quoted_html_relpath: None,
                        raw_eml_relpath: None,
                    },
                    remote_thread_id: Some("gm_th_muted".to_string()),
                    collection_ids: vec![(inbox_id, None)],
                    attachments: Vec::new(),
                    invite_links: Vec::new(),
                }],
                ..Default::default()
            },
        )
        .expect("seed thread");

    // Mute and archive thread
    store
        .mute_thread(account_id, thread_id, true)
        .expect("mute");
    store
        .mark_done_archive(account_id, thread_id)
        .expect("archive");
    handle.flush_outbox().await.expect("flush initial archive");
    wait_for_outbox_empty(&store, account_id).await;

    // Step 1: Group reply arrives (To: team@acme.dev, Cc: me@acme.dev) -> MUST BE SUPPRESSED!
    let group_reply_raw = build_rfc5322_message(&OutgoingMessageDraft {
        message_id: Some("<reply-group@acme.dev>".to_string()),
        in_reply_to: Some("<root-mute@acme.dev>".to_string()),
        references: vec!["<root-mute@acme.dev>".to_string()],
        from: EmailAddress::new(Some("Bob"), "bob@acme.dev"),
        to: vec![EmailAddress::new(Some("Team"), "team@acme.dev")],
        cc: vec![EmailAddress::new(Some("Me"), "me@acme.dev")],
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "Re: Noisy Thread".to_string(),
        date: Some(now - ChronoDuration::minutes(2)),
        text_plain: "Me too +1".to_string(),
        text_html: None,
        inline_resources: Vec::new(),
        attachments: Vec::new(),
        calendar_part: None,
    })
    .expect("build group reply");

    remote.deliver("m_group_reply", "gm_th_muted", group_reply_raw);
    handle.sync_now().await.expect("sync group reply");
    wait_for_sync_idle(&dirty_rx, account_id).await;
    wait_for_outbox_empty(&store, account_id).await;

    let after_group = store
        .get_thread_summary(thread_id)
        .expect("get")
        .expect("exists");
    assert!(after_group.is_muted);
    assert!(
        !after_group.in_inbox,
        "muted thread must suppress group reply from re-entering INBOX"
    );
    assert!(after_group.is_done_archived);

    // Step 2: Direct sole-To reply arrives (To: me@acme.dev) -> MUST RE-ENTER INBOX!
    let direct_reply_raw = build_rfc5322_message(&OutgoingMessageDraft {
        message_id: Some("<reply-direct@acme.dev>".to_string()),
        in_reply_to: Some("<reply-group@acme.dev>".to_string()),
        references: vec![
            "<root-mute@acme.dev>".to_string(),
            "<reply-group@acme.dev>".to_string(),
        ],
        from: EmailAddress::new(Some("Carol"), "carol@acme.dev"),
        to: vec![EmailAddress::new(Some("Me"), "me@acme.dev")],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "Re: Noisy Thread".to_string(),
        date: Some(now),
        text_plain: "Hey Me, we specifically need your approval here.".to_string(),
        text_html: None,
        inline_resources: Vec::new(),
        attachments: Vec::new(),
        calendar_part: None,
    })
    .expect("build direct reply");

    remote.deliver("m_direct_reply", "gm_th_muted", direct_reply_raw);
    handle.sync_now().await.expect("sync direct reply");
    wait_for_sync_idle(&dirty_rx, account_id).await;
    wait_for_outbox_empty(&store, account_id).await;

    let after_direct = store
        .get_thread_summary(thread_id)
        .expect("get")
        .expect("exists");
    assert!(
        after_direct.in_inbox,
        "direct sole-To reply on muted thread must re-enter INBOX"
    );

    assert_eq!(
        remote.count(|mutation| matches!(
            mutation,
            RemoteMutation::SetThreadsDone { is_done: true, .. }
        )),
        2,
        "the first archive and the suppressed group reply both reach the server"
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn undo_send_hold_timer_expires_naturally_and_transmits_via_coordinator() {
    let (_dir, store, account_id, _inbox_id, handle, join, _dirty_rx, remote) =
        setup_store_and_coordinator(SyncCursor::None).await;

    let compiled = compile_markdown_to_mime(&MarkdownComposeRequest {
        mode: ComposeMode::New,
        message_id: Some("<natural-expiry-1@gpui-mail.acme.dev>".to_string()),
        from: EmailAddress::new(Some("Me"), "me@acme.dev"),
        to: vec![EmailAddress::new(Some("Alice"), "alice@acme.dev")],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "Natural Hold Expiry".to_string(),
        date: Some(Utc::now()),
        in_reply_to: None,
        references: Vec::new(),
        markdown_body: "Deliver once hold timer elapses.".to_string(),
        html_body: None,
        signature_html: None,
        quoted_context: None,
        inline_resources: Vec::new(),
        attachments: Vec::new(),
    })
    .expect("compile");

    let blob = store
        .blobs()
        .write_raw_eml(account_id, &compiled.raw_rfc5322)
        .expect("write blob");

    store
        .enqueue_send_with_hold(SendHoldRequest {
            account_id,
            thread_id: None,
            from: EmailAddress::new(Some("Me"), "me@acme.dev"),
            to: vec![EmailAddress::new(Some("Alice"), "alice@acme.dev")],
            subject: "Natural Hold Expiry".to_string(),
            snippet: "Deliver once hold timer elapses.".to_string(),
            rfc_message_id: compiled.rfc_message_id,
            raw_eml_relpath: blob.relpath,
            associated_remote_draft_id: None,
            hold_duration_secs: 1,
            now: Utc::now(),
        })
        .expect("enqueue 1s hold");

    // First flush observes pending_hold and schedules coordinator's exact wake timer.
    handle.flush_outbox().await.expect("schedule wake timer");
    assert!(
        store
            .has_pending_hold_sends()
            .expect("still held initially")
    );

    // Coordinator wakes automatically after 1s hold expires and transmits without any extra command.
    wait_for_outbox_empty(&store, account_id).await;
    assert!(!store.has_pending_hold_sends().expect("hold cleared"));

    assert_eq!(remote.count(is_send), 1);

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

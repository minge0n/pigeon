mod support;

use std::sync::Arc;
use std::time::Duration;

use pigeon_connector::caldav::{CalDavConfig, CalDavConnector};
use pigeon_connector::coordinator::{
    AccountCoordinator, CoordinatorCalendar, CoordinatorConfig, CoordinatorConnection,
    PowerFocusState,
};
use pigeon_connector::driver::{
    AccountSyncDriver, ConnectorError, InMemoryConnectorStore, RemoteAttachmentRef,
    RemoteSearchQuery,
};
use pigeon_connector::fake::FakeMailConnector;
use pigeon_connector::imap_smtp::{ImapAuth, ImapSmtpConfig, ImapSmtpConnector};
use pigeon_connector::{PimStoreCalendarAdapter, PimStoreMailAdapter};
use pigeon_core::mime::OutgoingAttachment;
use pigeon_core::model::{
    AccountId, BodyCacheState, DirtyEvent, EmailAddress, OutboxOp, OutboxStatus, OutboxTargetKind,
    SyncState, SystemRole,
};
use pigeon_store::FolderScope;
use support::imap_server::{MailServer, ServerOptions, SyncSupport};
use support::{
    Client, ME, Mail, auth, eventually, imap_config, mail, open_store, open_store_in, quiet_config,
};

async fn recv_state(rx: &async_channel::Receiver<DirtyEvent>, wanted: fn(&SyncState) -> bool) {
    recv_matching(
        rx,
        |event| matches!(event, DirtyEvent::SyncStatusChanged { state, .. } if wanted(state)),
    )
    .await;
}

async fn recv_matching<F>(rx: &async_channel::Receiver<DirtyEvent>, predicate: F) -> DirtyEvent
where
    F: Fn(&DirtyEvent) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for expected DirtyEvent"
        );
        let event = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("dirty event timeout")
            .expect("dirty channel open");
        if predicate(&event) {
            return event;
        }
    }
}

#[tokio::test]
async fn coordinator_syncs_fake_driver_and_drains_coalesced_outbox_with_dirty_events() {
    let account_id = AccountId::new_v7();
    let store = Arc::new(InMemoryConnectorStore::new());
    let fake = FakeMailConnector::seeded_default("me@example.com");
    let applied_log = fake.applied_mutations_handle();

    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let config = CoordinatorConfig {
        focused_poll_interval: Duration::from_secs(60),
        base_backoff: Duration::from_millis(20),
        ..CoordinatorConfig::default()
    };

    let (handle, join) =
        AccountCoordinator::spawn(account_id, Box::new(fake), store.clone(), dirty_tx, config);

    handle.sync_now().await.expect("send SyncNow");

    let mut synced_thread_ids = Vec::new();
    let mut phase1_batch_len = None;
    loop {
        let ev = recv_matching(&dirty_rx, |ev| {
            matches!(
                ev,
                DirtyEvent::ThreadsChanged { .. }
                    | DirtyEvent::SyncStatusChanged {
                        state: SyncState::Idle,
                        ..
                    }
            )
        })
        .await;
        match ev {
            DirtyEvent::ThreadsChanged {
                account_id: ev_acc,
                thread_ids,
            } => {
                assert_eq!(ev_acc, account_id);
                if phase1_batch_len.is_none() {
                    phase1_batch_len = Some(thread_ids.len());
                }
                synced_thread_ids.extend(thread_ids);
            }
            DirtyEvent::SyncStatusChanged {
                state: SyncState::Idle,
                ..
            } => break,
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert_eq!(phase1_batch_len, Some(2), "Inbox threads sync in Phase 1");
    assert_eq!(
        synced_thread_ids.len(),
        3,
        "Remaining non-Inbox thread syncs in Phase 2"
    );

    let t1 = store
        .thread_by_remote_id(account_id, "fake-t1")
        .expect("fake-t1 synced");
    assert!(t1.in_inbox);
    assert!(!t1.is_done_archived);

    let t3 = store
        .thread_by_remote_id(account_id, "fake-t3")
        .expect("fake-t3 synced");
    assert!(!t3.in_inbox);
    assert!(t3.is_done_archived);

    // Enqueue rapid toggles Done -> Active -> Done on fake-t1; coordinator must coalesce to 1 remote mutation.
    store
        .enqueue_outbox_mutation(
            account_id,
            OutboxTargetKind::Thread,
            t1.id.to_string(),
            OutboxOp::SetThreadsDone {
                thread_ids: vec![t1.id],
                is_done: true,
            },
            None,
        )
        .expect("enqueue done 1");
    store
        .enqueue_outbox_mutation(
            account_id,
            OutboxTargetKind::Thread,
            t1.id.to_string(),
            OutboxOp::SetThreadsDone {
                thread_ids: vec![t1.id],
                is_done: false,
            },
            None,
        )
        .expect("enqueue reopen");
    store
        .enqueue_outbox_mutation(
            account_id,
            OutboxTargetKind::Thread,
            t1.id.to_string(),
            OutboxOp::SetThreadsDone {
                thread_ids: vec![t1.id],
                is_done: true,
            },
            None,
        )
        .expect("enqueue done 2");

    handle.flush_outbox().await.expect("send FlushOutbox");

    let _ = recv_matching(&dirty_rx, |ev| {
        matches!(ev, DirtyEvent::ThreadsChanged { thread_ids, .. } if thread_ids.contains(&t1.id))
    })
    .await;

    assert!(store.outbox_for_account(account_id).is_empty());
    assert_eq!(applied_log.read().expect("read applied log").len(), 1);

    let updated_t1 = store
        .thread_by_remote_id(account_id, "fake-t1")
        .expect("fake-t1 present");
    assert!(!updated_t1.in_inbox);
    assert!(updated_t1.is_done_archived);

    handle.shutdown().await.expect("shutdown");
    join.await.expect("actor exits cleanly");
}

#[tokio::test]
async fn coordinator_rolls_back_optimistic_mutation_and_emits_event_on_permanent_failure() {
    let account_id = AccountId::new_v7();
    let store = Arc::new(InMemoryConnectorStore::new());
    let fake = FakeMailConnector::seeded_default("me@example.com");
    let fault_handle = fake.faults_handle();

    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let (handle, join) = AccountCoordinator::spawn(
        account_id,
        Box::new(fake),
        store.clone(),
        dirty_tx,
        CoordinatorConfig::default(),
    );

    handle.sync_now().await.expect("sync now");
    let _ = recv_matching(&dirty_rx, |ev| {
        matches!(
            ev,
            DirtyEvent::SyncStatusChanged {
                state: SyncState::Idle,
                ..
            }
        )
    })
    .await;

    let t1 = store
        .thread_by_remote_id(account_id, "fake-t1")
        .expect("fake-t1 synced");
    assert!(t1.in_inbox);

    let mutation = store
        .enqueue_outbox_mutation(
            account_id,
            OutboxTargetKind::Thread,
            t1.id.to_string(),
            OutboxOp::SetThreadsDone {
                thread_ids: vec![t1.id],
                is_done: true,
            },
            None,
        )
        .expect("enqueue mark done");

    // Optimistic state is Done before network failure.
    let optimistic_t1 = store
        .thread_by_remote_id(account_id, "fake-t1")
        .expect("t1 exists");
    assert!(!optimistic_t1.in_inbox);
    assert!(optimistic_t1.is_done_archived);

    fault_handle
        .write()
        .expect("fault lock")
        .mutation_errors
        .push_back(ConnectorError::Permanent(
            "label rejected by server".to_string(),
        ));

    handle.flush_outbox().await.expect("flush outbox");

    let rollback_ev = recv_matching(&dirty_rx, |ev| {
        matches!(ev, DirtyEvent::MutationRolledBack { mutation_id, .. } if *mutation_id == mutation.id)
    })
    .await;
    assert!(matches!(rollback_ev, DirtyEvent::MutationRolledBack { .. }));

    // Local thread state must be rolled back to Active INBOX.
    let restored_t1 = store
        .thread_by_remote_id(account_id, "fake-t1")
        .expect("t1 restored");
    assert!(restored_t1.in_inbox);
    assert!(!restored_t1.is_done_archived);

    handle.shutdown().await.expect("shutdown");
    join.await.expect("actor exits");
}

#[tokio::test]
async fn coordinator_recovers_from_rate_limited_429_retry_after_backoff() {
    let account_id = AccountId::new_v7();
    let store = Arc::new(InMemoryConnectorStore::new());
    let fake = FakeMailConnector::seeded_default("me@example.com");
    let fault_handle = fake.faults_handle();

    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let config = CoordinatorConfig {
        focused_poll_interval: Duration::from_secs(60),
        base_backoff: Duration::from_millis(10),
        max_backoff: Duration::from_millis(200),
        jitter_ratio: 0.0,
        ..CoordinatorConfig::default()
    };

    let (handle, join) =
        AccountCoordinator::spawn(account_id, Box::new(fake), store.clone(), dirty_tx, config);

    handle.sync_now().await.expect("initial sync");
    let _ = recv_matching(&dirty_rx, |ev| {
        matches!(
            ev,
            DirtyEvent::SyncStatusChanged {
                state: SyncState::Idle,
                ..
            }
        )
    })
    .await;

    let t1 = store
        .thread_by_remote_id(account_id, "fake-t1")
        .expect("t1 exists");
    store
        .enqueue_outbox_mutation(
            account_id,
            OutboxTargetKind::Thread,
            t1.id.to_string(),
            OutboxOp::SetThreadsDone {
                thread_ids: vec![t1.id],
                is_done: true,
            },
            None,
        )
        .expect("enqueue done");

    fault_handle
        .write()
        .expect("fault lock")
        .mutation_errors
        .push_back(ConnectorError::RateLimited { retry_after_ms: 40 });

    handle.flush_outbox().await.expect("flush outbox");

    // Coordinator should emit Backoff and then automatically retry after 40ms and complete the outbox.
    let _ = recv_matching(&dirty_rx, |ev| {
        matches!(
            ev,
            DirtyEvent::SyncStatusChanged {
                state: SyncState::Backoff { .. },
                ..
            }
        )
    })
    .await;

    let _ = recv_matching(&dirty_rx, |ev| {
        matches!(ev, DirtyEvent::ThreadsChanged { thread_ids, .. } if thread_ids.contains(&t1.id))
    })
    .await;

    assert!(store.outbox_for_account(account_id).is_empty());

    handle.shutdown().await.expect("shutdown");
    join.await.expect("actor exits");
}

fn working_connection() -> CoordinatorConnection {
    CoordinatorConnection {
        driver: Some(Box::new(FakeMailConnector::seeded_default(
            "me@example.com",
        ))),
        calendar: None,
        forgets_sync_cursor: false,
    }
}

async fn reconfigured_coordinator_syncs(
    driver: Box<dyn AccountSyncDriver>,
    stuck_in: fn(&SyncState) -> bool,
) {
    let account_id = AccountId::new_v7();
    let store = Arc::new(InMemoryConnectorStore::new());
    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let (handle, _join) = AccountCoordinator::spawn(
        account_id,
        driver,
        store.clone(),
        dirty_tx,
        CoordinatorConfig::default(),
    );
    handle.sync_now().await.expect("send SyncNow");
    recv_state(&dirty_rx, stuck_in).await;

    tokio::time::timeout(
        Duration::from_secs(3),
        handle.reconfigure(working_connection()),
    )
    .await
    .expect("the old servers do not delay the change")
    .expect("send Reconfigure");
    recv_state(&dirty_rx, |state| *state == SyncState::Idle).await;
    assert!(store.thread_by_remote_id(account_id, "fake-t1").is_some());
}

#[tokio::test]
async fn new_credentials_resume_an_account_that_waits_for_sign_in() {
    let revoked = FakeMailConnector::seeded_default("me@example.com");
    revoked
        .faults_handle()
        .write()
        .expect("fault lock")
        .sync_errors
        .push_back(ConnectorError::AuthRevoked("Invalid credentials".into()));

    reconfigured_coordinator_syncs(
        Box::new(revoked),
        |state| matches!(state, SyncState::AuthRequired { reason } if reason == "Invalid credentials"),
    )
    .await;
}

#[tokio::test]
async fn new_servers_replace_a_pull_that_hangs_on_a_dead_one() {
    let dead = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let mut config = ImapSmtpConfig::standard("me@example.com", "127.0.0.1", "127.0.0.1");
    config.imap_port = dead.local_addr().expect("address").port();
    let hanging = ImapSmtpConnector::new(
        config,
        ImapAuth::Login {
            username: "me@example.com".to_string(),
            password: "secret".to_string().into(),
        },
    );

    reconfigured_coordinator_syncs(Box::new(hanging), SyncState::is_syncing).await;
}

#[tokio::test]
async fn a_new_mail_server_gets_its_folders_listed() {
    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let (handle, _join) = AccountCoordinator::spawn_connection(
        AccountId::new_v7(),
        working_connection(),
        Arc::new(InMemoryConnectorStore::new()),
        dirty_tx,
        CoordinatorConfig::default(),
    );
    handle.sync_now().await.expect("send SyncNow");
    recv_state(&dirty_rx, |state| *state == SyncState::Idle).await;

    let other_server = CoordinatorConnection {
        forgets_sync_cursor: true,
        ..working_connection()
    };
    handle
        .reconfigure(other_server)
        .await
        .expect("send Reconfigure");
    recv_matching(&dirty_rx, |event| {
        matches!(event, DirtyEvent::CollectionsChanged { .. })
    })
    .await;
}

#[tokio::test]
async fn a_calendar_that_cannot_sync_is_reported_while_mail_arrives() {
    let account_id = AccountId::new_v7();
    let mail = Arc::new(InMemoryConnectorStore::new());
    let dir = tempfile::tempdir().expect("tempdir");
    let calendars = pigeon_store::PimStore::open(
        pigeon_store::StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
        Arc::new(pigeon_store::MemoryCredentialVault::new()),
    )
    .expect("open store");
    let unreachable = CalDavConfig::basic("http://127.0.0.1:1/", "me@example.com", "secret")
        .with_insecure_http(true);
    let calendar = CoordinatorCalendar {
        connector: Box::new(
            CalDavConnector::new(unreachable, account_id, "me@example.com")
                .expect("CalDAV connector"),
        ),
        store: Arc::new(PimStoreCalendarAdapter::new(calendars)),
    };
    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let (handle, _join) = AccountCoordinator::spawn_with_calendar(
        account_id,
        working_connection().driver.expect("mail driver"),
        mail.clone(),
        Some(calendar),
        dirty_tx,
        CoordinatorConfig::default(),
    );
    handle.sync_now().await.expect("send SyncNow");
    recv_state(
        &dirty_rx,
        |state| matches!(state, SyncState::Error { message } if message.starts_with("Calendar sync failed")),
    )
    .await;
    assert!(mail.thread_by_remote_id(account_id, "fake-t1").is_some());
}

#[test]
fn coordinator_config_adapts_its_intervals_and_bounds_its_backoff() {
    let cfg = CoordinatorConfig::default();
    assert_eq!(
        cfg.poll_interval_for(PowerFocusState::Focused),
        Duration::from_secs(15)
    );
    assert_eq!(
        cfg.poll_interval_for(PowerFocusState::BackgroundAc),
        Duration::from_secs(60)
    );
    assert_eq!(
        cfg.poll_interval_for(PowerFocusState::BatteryLowPower),
        Duration::from_secs(180)
    );

    let status_intervals = [
        PowerFocusState::Focused,
        PowerFocusState::BackgroundAc,
        PowerFocusState::BatteryLowPower,
    ]
    .map(|state| cfg.status_interval_for(state).as_secs());
    assert_eq!(status_intervals, [30, 120, 600]);

    let respected = cfg.compute_backoff(1, Some(7_000), 0);
    assert!(respected >= Duration::from_secs(7));

    let capped = cfg.compute_backoff(20, None, 1);
    assert!(capped <= cfg.max_backoff);
}

const EVERY_SYNC_SUPPORT: [SyncSupport; 3] = [
    SyncSupport::QResync,
    SyncSupport::CondStore,
    SyncSupport::PlainUids,
];

fn with_sync(sync: SyncSupport) -> ServerOptions {
    ServerOptions {
        sync,
        ..ServerOptions::default()
    }
}

// ---------------------------------------------------------------------------
// Two-way sync (ACT-017)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn changes_from_another_device_arrive_with_the_next_sync() {
    for sync in EVERY_SYNC_SUPPORT {
        let server = MailServer::start_with(with_sync(sync)).await;
        let read = server.deliver("INBOX", mail("read", "Read elsewhere"));
        let starred = server.deliver("INBOX", mail("starred", "Starred elsewhere"));
        let deleted = server.deliver("INBOX", mail("deleted", "Deleted elsewhere"));
        let archived = server.deliver("INBOX", mail("archived", "Archived elsewhere"));
        let client = Client::connect(&server);
        client.sync_ok().await;
        assert_eq!(client.inbox().len(), 4, "{sync:?}");
        assert_eq!(client.thread("Read elsewhere").unread_count, 1);

        server.set_flag("INBOX", read, "\\Seen", true);
        server.set_flag("INBOX", starred, "\\Flagged", true);
        server.expunge("INBOX", deleted);
        server.move_mail("INBOX", archived, "Archive");
        let downloads = server.body_fetches();
        client.sync_ok().await;

        assert_eq!(client.thread("Read elsewhere").unread_count, 0, "{sync:?}");
        assert!(client.thread("Starred elsewhere").is_starred, "{sync:?}");
        let inbox: Vec<String> = client.inbox().into_iter().map(|t| t.subject).collect();
        assert_eq!(inbox.len(), 2, "{sync:?}: {inbox:?}");
        let done: Vec<String> = client.done().into_iter().map(|t| t.subject).collect();
        assert_eq!(done, ["Archived elsewhere"], "{sync:?}");
        assert_eq!(server.body_fetches(), downloads, "{sync:?}");

        server.set_flag("INBOX", read, "\\Seen", false);
        client.sync_ok().await;
        assert_eq!(client.thread("Read elsewhere").unread_count, 1, "{sync:?}");
    }
}

#[tokio::test]
async fn a_message_is_downloaded_once_however_many_copies_it_has() {
    for sync in EVERY_SYNC_SUPPORT {
        let server = MailServer::start_with(with_sync(sync)).await;
        server.add_folder("Projects", None);
        server.deliver("INBOX", mail("twice", "In two folders"));
        server.deliver("Projects", mail("twice", "In two folders"));
        server.deliver("INBOX", mail("resent", "Delivered twice"));
        server.deliver("INBOX", mail("resent", "Delivered twice"));
        server.deliver("INBOX", mail("filed", "Filed by Pigeon"));
        let client = Client::connect(&server);
        client.sync_ok().await;
        let downloads = server.body_fetches();
        assert_eq!(downloads, 4, "{sync:?}: a folder is read in one go");

        client
            .store
            .mark_done_archive(client.account_id, client.thread("Filed by Pigeon").id)
            .expect("mark done");
        client.flush().await;
        for _ in 0..3 {
            client.sync_ok().await;
        }

        assert_eq!(server.body_fetches(), downloads, "{sync:?}");
        assert_eq!(client.message_count(), 3, "{sync:?}");
        let projects = client.folder("Projects").id;
        assert_eq!(
            client.in_folder(FolderScope::Collection(projects)).len(),
            1,
            "{sync:?}"
        );
        assert_eq!(client.done().len(), 1, "{sync:?}");
    }
}

#[tokio::test]
async fn copies_with_different_flags_do_not_flip_a_message_back_and_forth() {
    let server = MailServer::start_with(with_sync(SyncSupport::PlainUids)).await;
    server.add_folder("Projects", None);
    server.deliver("INBOX", mail("copied", "Copied"));
    let read_copy = server.deliver_with_flags("Projects", mail("copied", "Copied"), &["\\Seen"]);
    let client = Client::connect(&server);
    for _ in 0..3 {
        client.sync_ok().await;
        assert_eq!(client.thread("Copied").unread_count, 1);
    }

    server.expunge("INBOX", 1);
    client.sync_ok().await;
    assert!(client.inbox().is_empty(), "the message left the inbox only");
    server.expunge("Projects", read_copy);
    client.sync_ok().await;
    assert_eq!(client.message_count(), 0, "its last copy is gone");
}

#[tokio::test]
async fn a_change_still_in_the_outbox_wins_over_what_the_server_says() {
    let server = MailServer::start().await;
    server.deliver("INBOX", mail("mine", "Mine"));
    let client = Client::connect(&server);
    client.sync_ok().await;
    let thread_id = client.thread("Mine").id;

    server.refuse("UID STORE", 2);
    client
        .store
        .set_unread(client.account_id, thread_id, false)
        .expect("mark read");
    server.set_flag("INBOX", 1, "\\Flagged", true);
    client.sync_ok().await;
    let thread = client.thread("Mine");
    assert!(thread.is_starred, "the server's news arrives");
    assert_eq!(thread.unread_count, 0, "the local change stays");

    client.outbox_empties().await;
    assert!(server.flags("INBOX", 1).contains("\\Seen"));
}

#[tokio::test]
async fn a_folder_that_is_numbered_again_or_renamed_is_not_downloaded_again() {
    for sync in EVERY_SYNC_SUPPORT {
        let server = MailServer::start_with(with_sync(sync)).await;
        server.add_folder("Old name", None);
        for id in ["one", "two"] {
            server.deliver("INBOX", mail(id, id));
            server.deliver("Old name", mail(&format!("{id}-filed"), "Filed"));
        }
        let client = Client::connect(&server);
        client.sync_ok().await;
        let downloads = server.body_fetches();
        let thread_id = client.thread("one").id;
        client
            .store
            .pin_thread(client.account_id, thread_id, true)
            .expect("pin");

        server.renumber("INBOX");
        server.add_folder("New name", None);
        for uid in server.uids("Old name") {
            server.move_mail("Old name", uid, "New name");
        }
        server.remove_folder("Old name");
        client.sync_ok().await;

        assert_eq!(server.body_fetches(), downloads, "{sync:?}");
        assert_eq!(client.inbox().len(), 2, "{sync:?}");
        let pinned = client.thread("one");
        assert_eq!(pinned.id, thread_id);
        assert!(pinned.is_pinned);
        assert!(client.folders().iter().all(|f| f.remote_id != "Old name"));
        let renamed = FolderScope::Collection(client.folder("New name").id);
        assert_eq!(client.in_folder(renamed).len(), 2, "{sync:?}");

        let known = server.uids("INBOX")[0];
        server.expunge("INBOX", known);
        client.sync_ok().await;
        assert_eq!(client.inbox().len(), 1, "{sync:?}: the new UIDs are known");
    }
}

// ---------------------------------------------------------------------------
// Triage (ACT-018)
// ---------------------------------------------------------------------------

/// One conversation: two messages from Alice in INBOX, and my answer in Sent.
fn deliver_conversation(server: &MailServer) {
    let answer = |id, from, parent| {
        Mail {
            id,
            subject: "Re: Plan",
            from,
            in_reply_to: Some(parent),
            ..Mail::default()
        }
        .build()
    };
    server.deliver("INBOX", mail("first", "Plan"));
    server.deliver_with_flags("Sent", answer("answer", ME, "first"), &["\\Seen"]);
    server.deliver("INBOX", answer("second", "alice@example.com", "answer"));
}

fn live_counts(server: &MailServer) -> [usize; 4] {
    ["INBOX", "Archive", "Sent", "Trash"].map(|folder| server.live_count(folder))
}

#[tokio::test]
async fn done_reopen_and_trash_move_only_the_mail_they_are_about() {
    let old_server = ServerOptions {
        sync: SyncSupport::PlainUids,
        has_move: false,
        has_uidplus: false,
        ..ServerOptions::default()
    };
    let without_move = ServerOptions {
        has_move: false,
        ..ServerOptions::default()
    };
    for options in [ServerOptions::default(), without_move, old_server] {
        let server = MailServer::start_with(options.clone()).await;
        deliver_conversation(&server);
        server.deliver("INBOX", mail("bystander", "Bystander"));
        let client = Client::connect(&server);
        client.sync_ok().await;
        let account_id = client.account_id;
        let conversation = client.thread("Re: Plan");
        assert_eq!(conversation.message_count, 3, "{options:?}");
        assert_eq!(live_counts(&server), [3, 0, 1, 0]);
        let downloads = server.body_fetches();

        client
            .store
            .mark_done_archive(account_id, conversation.id)
            .expect("mark done");
        client.flush().await;
        assert_eq!(live_counts(&server), [1, 2, 1, 0], "{options:?}: Done");
        assert!(client.thread("Re: Plan").is_done_archived);

        // The server is still changed after a move, so the new UIDs are known.
        client
            .store
            .set_starred(account_id, conversation.id, true)
            .expect("star");
        client.flush().await;
        for uid in server.uids("Archive") {
            assert!(server.flags("Archive", uid).contains("\\Flagged"));
        }

        client
            .store
            .reopen_to_inbox(account_id, conversation.id)
            .expect("reopen");
        client.flush().await;
        assert_eq!(live_counts(&server), [3, 0, 1, 0], "{options:?}: Reopen");
        assert!(client.thread("Re: Plan").in_inbox);

        let trashed = client
            .store
            .move_to_trash(account_id, conversation.id)
            .expect("trash");
        client.flush().await;
        assert_eq!(live_counts(&server), [1, 0, 1, 2], "{options:?}: Trash");
        assert!(client.thread("Re: Plan").in_trash_only);

        assert!(
            !client
                .store
                .cancel_waiting_mutation(trashed.mutation_id)
                .expect("undo"),
            "a move that was sent takes another move to undo"
        );
        client
            .store
            .untrash_thread(account_id, conversation.id, true)
            .expect("undo trash");
        client.flush().await;
        assert_eq!(live_counts(&server), [3, 0, 1, 0], "{options:?}: Undo");

        client.sync_ok().await;
        client.sync_ok().await;
        assert_eq!(client.inbox().len(), 2, "{options:?}");
        assert_eq!(client.message_count(), 4, "{options:?}");
        assert_eq!(server.body_fetches(), downloads, "{options:?}");
        assert_eq!(client.failed_changes(), 0, "{options:?}");
    }
}

#[tokio::test]
async fn several_threads_move_with_one_command_for_each_folder() {
    let server = MailServer::start().await;
    server.add_folder("Projects", None);
    for id in ["a", "b", "c"] {
        server.deliver("INBOX", mail(id, id));
    }
    server.deliver("Projects", mail("d", "d"));
    let client = Client::connect(&server);
    client.sync_ok().await;
    server.clear_log();

    for id in ["a", "b", "c", "d"] {
        client
            .store
            .move_to_trash(client.account_id, client.thread(id).id)
            .expect("trash");
    }
    client.flush().await;

    let moves: Vec<String> = server
        .log()
        .into_iter()
        .filter(|line| line.starts_with("UID MOVE"))
        .collect();
    assert_eq!(moves, ["UID MOVE 1:3 Trash", "UID MOVE 1 Trash"]);
    assert_eq!(server.count("Trash"), 4);
    client
        .store
        .untrash_thread(client.account_id, client.thread("b").id, true)
        .expect("undo one");
    client.flush().await;
    let restored = server.uids("INBOX");
    assert_eq!(restored.len(), 1, "every message knows its own new UID");
    let raw = String::from_utf8(server.raw("INBOX", restored[0])).expect("text");
    assert!(raw.contains("Subject: b"));
}

#[tokio::test]
async fn without_uidplus_nothing_is_expunged_that_others_marked() {
    let server = MailServer::start_with(ServerOptions {
        has_move: false,
        has_uidplus: false,
        ..ServerOptions::default()
    })
    .await;
    server.deliver_with_flags("INBOX", mail("marked", "Marked elsewhere"), &["\\Deleted"]);
    server.deliver("INBOX", mail("mine", "Mine"));
    let client = Client::connect(&server);
    client.sync_ok().await;
    assert_eq!(client.inbox().len(), 1, "a deleted message is not shown");

    client
        .store
        .mark_done_archive(client.account_id, client.thread("Mine").id)
        .expect("mark done");
    client.flush().await;
    client.sync_ok().await;
    assert_eq!(server.commands("EXPUNGE"), 0);
    assert_eq!(server.count("INBOX"), 2);
    assert_eq!(server.live_count("Archive"), 1);
    assert!(client.inbox().is_empty(), "the marked original stays away");
}

#[tokio::test]
async fn threads_move_to_folders_and_spam_and_can_be_deleted_for_good() {
    let server = MailServer::start().await;
    server.add_folder("Projects", None);
    for id in ["project", "junk", "gone", "kept"] {
        server.deliver("INBOX", mail(id, id));
    }
    let client = Client::connect(&server);
    client.sync_ok().await;
    let account_id = client.account_id;
    let store = &client.store;
    let inbox = client.folder("INBOX").id;
    let projects = client.folder("Projects").id;
    let spam = FolderScope::Role(SystemRole::Spam);

    let project = client.thread("project").id;
    store
        .move_thread(account_id, project, projects, None)
        .expect("move");
    assert_eq!(
        client.in_folder(FolderScope::Collection(projects)).len(),
        1,
        "the move shows before the server knows of it"
    );
    client.flush().await;
    assert_eq!(server.count("Projects"), 1);
    store
        .move_thread(account_id, project, inbox, Some(projects))
        .expect("move back");
    client.flush().await;
    assert_eq!(server.count("Projects"), 0);

    let junk = client.thread("junk").id;
    store
        .set_thread_spam(account_id, junk, true)
        .expect("mark spam");
    client.flush().await;
    assert_eq!(server.count("Junk"), 1);
    assert_eq!(client.in_folder(spam).len(), 1);
    assert_eq!(client.inbox().len(), 3);
    assert!(client.done().is_empty(), "spam is not Done");
    store
        .set_thread_spam(account_id, junk, false)
        .expect("not spam");
    client.flush().await;
    assert_eq!(server.count("Junk"), 0);
    assert_eq!(client.inbox().len(), 4);

    let gone = client.thread("gone").id;
    let source = client.detail(gone).messages[0].raw_eml_relpath.clone();
    store.move_to_trash(account_id, gone).expect("trash");
    client.flush().await;
    store
        .delete_thread_forever(account_id, gone)
        .expect("delete forever");
    client.flush().await;
    assert_eq!(server.count("Trash"), 0);
    assert_eq!(server.count("INBOX"), 3);
    assert_eq!(client.message_count(), 3);
    let source = source.expect("source");
    eventually("its text to be deleted from this Mac as well", || {
        store
            .blobs()
            .read_raw_eml(&source, None)
            .is_err()
            .then_some(())
    })
    .await;
}

#[tokio::test]
async fn emptying_trash_spares_mail_that_was_not_in_it_yet() {
    let server = MailServer::start().await;
    for number in 0..5 {
        server.deliver("Trash", mail(&format!("old-{number}"), "Old"));
    }
    server.deliver("INBOX", mail("offline", "Trashed offline"));
    let mut config = imap_config(&server);
    config.eager_body_messages = 2;
    let client = Client::connect_with(
        config,
        CoordinatorConfig {
            backfill_pause: Duration::from_secs(3600),
            ..quiet_config()
        },
    );
    client.sync_ok().await;
    let trash = client.folder("Trash").id;
    assert_eq!(client.in_folder(FolderScope::Trash).len(), 2);

    server.stop();
    client
        .store
        .move_to_trash(client.account_id, client.thread("Trashed offline").id)
        .expect("trash");
    client
        .store
        .empty_collection(client.account_id, trash)
        .expect("empty trash");
    assert!(client.in_folder(FolderScope::Trash).is_empty());
    server.deliver("Trash", mail("later", "Trashed on another device"));
    server.restart().await;
    client.sync_ok().await;
    client.outbox_empties().await;

    let left = server.uids("Trash");
    assert_eq!(left.len(), 1, "older mail that was not listed goes too");
    let raw = String::from_utf8(server.raw("Trash", left[0])).expect("text");
    assert!(raw.contains("Trashed on another device"));
    client.sync_ok().await;
    assert_eq!(client.in_folder(FolderScope::Trash).len(), 1);
}

#[tokio::test]
async fn a_conversation_with_only_sent_mail_is_not_done() {
    let server = MailServer::start().await;
    let sent = Mail {
        id: "sent",
        subject: "Only sent",
        from: ME,
        ..Mail::default()
    };
    server.deliver_with_flags("Sent", sent.build(), &["\\Seen"]);
    server.deliver("Archive", mail("archived", "Archived"));
    let client = Client::connect(&server);
    client.sync_ok().await;
    client.queue_send("queued", "Just sent");
    let sent = || client.in_folder(FolderScope::Role(SystemRole::Sent)).len();
    assert_eq!(sent(), 2, "a queued message shows in Sent");
    let done = || -> Vec<String> { client.done().into_iter().map(|t| t.subject).collect() };
    assert_eq!(done(), ["Archived"]);
    client.flush().await;
    client.sync_ok().await;
    assert_eq!(done(), ["Archived"]);
    assert_eq!(sent(), 2);
}

#[tokio::test]
async fn a_snoozed_thread_that_wakes_is_not_moved_on_the_server() {
    let server = MailServer::start().await;
    server.deliver("INBOX", mail("later", "Later"));
    let client = Client::connect(&server);
    client.sync_ok().await;
    let inbox = client.folder("INBOX").id;
    let wakes_at = chrono::Utc::now() + chrono::Duration::milliseconds(50);
    let now = chrono::Utc::now();
    client
        .store
        .snooze_thread(
            client.account_id,
            client.thread("Later").id,
            wakes_at,
            vec![inbox],
            now,
        )
        .expect("snooze");
    assert!(client.inbox().is_empty());
    client.handle.flush_outbox().await.expect("flush");
    eventually("the thread to wake", || {
        (client.inbox().len() == 1).then_some(())
    })
    .await;
    client.flush().await;
    assert_eq!(client.failed_changes(), 0);
    assert_eq!(server.commands("UID MOVE"), 0);
}

// ---------------------------------------------------------------------------
// Backfill, hydration, and search (ACT-019)
// ---------------------------------------------------------------------------

fn deliver_many(server: &MailServer, count: u32) {
    for number in 1..=count {
        let raw = Mail {
            id: &format!("bulk-{number}"),
            subject: &format!("Message {number:04}"),
            body: &format!("needle-{number:04}"),
            ..Mail::default()
        }
        .build();
        server.deliver("INBOX", raw);
    }
}

#[tokio::test]
async fn a_mailbox_larger_than_the_first_window_arrives_completely_across_a_restart() {
    for sync in EVERY_SYNC_SUPPORT {
        let server = MailServer::start_with(with_sync(sync)).await;
        deliver_many(&server, 260);
        let (dir, store, account_id) = open_store();
        let no_backfill = CoordinatorConfig {
            backfill_pause: Duration::from_secs(3600),
            ..quiet_config()
        };
        let client = Client::resume(store, account_id, imap_config(&server), no_backfill);
        client.sync_ok().await;
        assert_eq!(client.message_count(), 100, "{sync:?}");
        assert_eq!(client.min_synced_uid("INBOX"), Some(161));
        let newest = client.inbox();
        assert!(newest.iter().any(|thread| thread.subject == "Message 0260"));
        client.quit().await;

        let store = open_store_in(&dir);
        let small_windows = CoordinatorConfig {
            backfill_window_messages: 25,
            ..quiet_config()
        };
        let client = Client::resume(store, account_id, imap_config(&server), small_windows);
        client.sync_ok().await;
        eventually("the backfill to finish", || {
            (client.min_synced_uid("INBOX") == Some(1)).then_some(())
        })
        .await;
        assert_eq!(client.message_count(), 260, "{sync:?}");
        assert_eq!(server.header_fetches(), 260, "{sync:?}: nothing twice");
        assert_eq!(server.body_fetches(), 100, "{sync:?}: old bodies wait");

        server.expunge("INBOX", 1);
        client.sync_ok().await;
        assert_eq!(client.message_count(), 259, "{sync:?}: old mail syncs too");
    }
}

#[tokio::test]
async fn a_message_is_downloaded_when_it_is_opened_and_only_once() {
    let server = MailServer::start().await;
    deliver_many(&server, 3);
    let mut config = imap_config(&server);
    config.eager_body_messages = 1;
    let client = Client::connect_with(config, quiet_config());
    client.sync_ok().await;
    eventually("the backfill to finish", || {
        (client.message_count() == 3).then_some(())
    })
    .await;
    let old = client.detail(client.thread("Message 0001").id).messages[0].clone();
    assert_eq!(old.body_cache_state, BodyCacheState::HeadersOnly);
    assert_eq!(old.from[0].email, "alice@example.com");
    assert_eq!(server.body_fetches(), 1);

    let (first, second) = tokio::join!(
        client.handle.hydrate_message(old.id),
        client.handle.hydrate_message(old.id)
    );
    first.expect("download");
    second.expect("nothing left to download");
    assert_eq!(server.body_fetches(), 2);
    let opened = client.detail(old.thread_id).messages[0].clone();
    assert_eq!(opened.id, old.id);
    assert_eq!(opened.body_cache_state, BodyCacheState::BodyCached);
    assert!(opened.plain_search_text.contains("needle-0001"));
    assert!(client.thread("Message 0001").in_inbox);

    let other = client.detail(client.thread("Message 0002").id).messages[0].id;
    server.expunge("INBOX", 2);
    let missing = client.handle.hydrate_message(other).await;
    assert!(matches!(missing, Err(ConnectorError::Refused(_))));
}

#[tokio::test]
async fn an_attachment_is_downloaded_from_the_server_that_has_it() {
    let server = MailServer::start().await;
    let raw = pigeon_core::mime::build_rfc5322_message(&pigeon_core::mime::OutgoingMessageDraft {
        message_id: Some("<files@example.com>".to_string()),
        in_reply_to: None,
        references: Vec::new(),
        from: EmailAddress::new(None::<String>, "alice@example.com"),
        to: vec![EmailAddress::new(None::<String>, ME)],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "Files".to_string(),
        date: None,
        text_plain: "See attached".to_string(),
        text_html: None,
        inline_resources: Vec::new(),
        attachments: vec![OutgoingAttachment {
            filename: "계약서.pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            bytes: b"%PDF-1.7 contract".to_vec(),
        }],
        calendar_part: None,
    })
    .expect("build message");
    server.deliver("INBOX", raw);
    let client = Client::connect(&server);
    client.sync_ok().await;
    let detail = client.detail(client.thread("Files").id);
    let attachment = &detail.attachments[0];
    assert_eq!(attachment.filename, "계약서.pdf");

    let bytes = client
        .handle
        .fetch_attachment(
            attachment.message_id,
            RemoteAttachmentRef {
                part_id: attachment.remote_part_id.clone(),
                filename: attachment.filename.clone(),
            },
        )
        .await
        .expect("download the attachment");
    assert_eq!(bytes, b"%PDF-1.7 contract");
}

#[tokio::test]
async fn a_search_on_the_server_finds_mail_that_is_not_here_yet() {
    let server = MailServer::start().await;
    deliver_many(&server, 40);
    let mut config = imap_config(&server);
    config.eager_body_messages = 5;
    let client = Client::connect_with(
        config,
        CoordinatorConfig {
            backfill_pause: Duration::from_secs(3600),
            ..quiet_config()
        },
    );
    client.sync_ok().await;
    assert_eq!(client.message_count(), 5);

    let search = |term: &str| RemoteSearchQuery {
        text: vec![term.to_string()],
        ..RemoteSearchQuery::default()
    };
    let found = client
        .handle
        .search_remote_threads(search("needle-0007"), 10)
        .await
        .expect("search");
    assert_eq!(found, [client.thread("Message 0007").id]);
    assert_eq!(client.message_count(), 6, "the match is stored now");

    let everything = RemoteSearchQuery {
        from: vec!["alice".to_string()],
        ..RemoteSearchQuery::default()
    };
    let found = client
        .handle
        .search_remote_threads(everything, 10)
        .await
        .expect("search");
    assert_eq!(found.len(), 10, "newest first, up to the limit");
    let nothing = client
        .handle
        .search_remote_threads(search("없는 말"), 10)
        .await
        .expect("a search in Korean");
    assert!(nothing.is_empty());

    client.sync_ok().await;
    assert_eq!(
        client.message_count(),
        11,
        "found mail survives the next sync"
    );
}

#[tokio::test]
async fn opening_a_message_does_not_wait_for_a_long_first_sync() {
    let server = MailServer::start().await;
    deliver_many(&server, 120);
    let mut config = imap_config(&server);
    config.eager_body_messages = 1;
    let client = Client::connect_with(config, quiet_config());
    client.sync_ok().await;
    eventually("the backfill to finish", || {
        (client.message_count() == 120).then_some(())
    })
    .await;
    let old = client.detail(client.thread("Message 0100").id).messages[0].id;

    for number in 0..40 {
        let folder = format!("Folder {number:02}");
        server.add_folder(&folder, None);
        for id in 0..5 {
            server.deliver(&folder, mail(&format!("{number}-{id}"), "Filed"));
        }
    }
    server.clear_log();
    client.handle.sync_now().await.expect("start a long sync");
    eventually("the sync to be under way", || {
        (server.commands("SELECT") > 3).then_some(())
    })
    .await;
    client
        .handle
        .hydrate_message(old)
        .await
        .expect("download during the sync");
    assert!(
        server.commands("SELECT") < 40,
        "the message came before the rest of the folders"
    );
    eventually("the sync to go on", || {
        (client.message_count() == 120 + 200).then_some(())
    })
    .await;
}

// ---------------------------------------------------------------------------
// Offline outbox (ACT-020)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn changes_made_offline_survive_the_outage_and_reach_the_server_once() {
    let server = MailServer::start().await;
    server.deliver("INBOX", mail("offline", "Offline"));
    let (dir, store, account_id) = open_store();
    let client = Client::resume(
        store,
        account_id,
        imap_config(&server),
        CoordinatorConfig {
            focused_poll_interval: Duration::from_millis(60),
            ..quiet_config()
        },
    );
    client.sync_ok().await;
    let thread_id = client.thread("Offline").id;

    server.stop();
    client
        .store
        .mark_done_archive(account_id, thread_id)
        .expect("mark done");
    client.queue_send("note", "Note");
    client.handle.flush_outbox().await.expect("flush");
    let mut retries = 0;
    while retries < 12 {
        client
            .wait_for_event("a retry", |event| {
                matches!(
                    event,
                    DirtyEvent::SyncStatusChanged {
                        state: SyncState::Backoff { .. },
                        ..
                    }
                )
            })
            .await;
        retries += 1;
    }

    let pending = client
        .store
        .list_pending_mail_outbox(account_id)
        .expect("outbox");
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().all(|change| change.attempts == 0));
    assert_eq!(pending[0].status, OutboxStatus::Paused);
    let pause = client.store.outbox_pause(account_id).expect("read pause");
    assert!(pause.is_some_and(|pause| !pause.reason.is_empty()));
    assert!(client.inbox().is_empty(), "Done stays Done");
    assert_eq!(client.failed_changes(), 0);

    // Quitting and starting again during the outage changes nothing.
    client.quit().await;
    let store = open_store_in(&dir);
    store
        .recover_outbox_on_startup(chrono::Utc::now())
        .expect("recover");
    let client = Client::resume(
        store,
        account_id,
        imap_config(&server),
        CoordinatorConfig {
            focused_poll_interval: Duration::from_millis(60),
            ..quiet_config()
        },
    );
    client.handle.flush_outbox().await.expect("flush");

    server.restart().await;
    client.outbox_empties().await;
    client.sync_ok().await;
    assert_eq!(server.sent().len(), 1, "one send");
    assert_eq!(live_counts(&server), [0, 1, 1, 0]);
    assert_eq!(client.done().len(), 1);
    assert!(
        client
            .store
            .outbox_pause(account_id)
            .expect("read pause")
            .is_none()
    );
    assert_eq!(client.failed_changes(), 0);
}

#[tokio::test]
async fn a_change_the_server_refuses_is_undone_after_five_tries() {
    let server = MailServer::start().await;
    server.deliver("INBOX", mail("stuck", "Stuck"));
    server.deliver("INBOX", mail("slow", "Slow"));
    let client = Client::connect(&server);
    client.sync_ok().await;
    let account_id = client.account_id;

    server.refuse("UID MOVE", 4);
    client
        .store
        .mark_done_archive(account_id, client.thread("Slow").id)
        .expect("mark done");
    client.flush().await;
    assert_eq!(client.failed_changes(), 0, "the fifth try worked");
    assert_eq!(server.count("Archive"), 1);

    server.refuse("UID MOVE", 5);
    client
        .store
        .mark_done_archive(account_id, client.thread("Stuck").id)
        .expect("mark done");
    client.handle.flush_outbox().await.expect("flush");
    client
        .wait_for_event("the change to be undone", |event| {
            matches!(event, DirtyEvent::MutationRolledBack { .. })
        })
        .await;
    assert!(client.thread("Stuck").in_inbox);
    assert_eq!(server.count("Archive"), 1);
    assert_eq!(client.failed_changes(), 1);
}

// ---------------------------------------------------------------------------
// Push and polling (ACT-021)
// ---------------------------------------------------------------------------

async fn is_idling(server: &MailServer) {
    let before = server.commands("IDLE");
    if before == 0 {
        eventually("the client to idle", || {
            (server.commands("IDLE") > before).then_some(())
        })
        .await;
    }
}

#[tokio::test]
async fn new_mail_is_pushed_without_polling() {
    let server = MailServer::start().await;
    let client = Client::connect(&server);
    client.sync_ok().await;
    is_idling(&server).await;
    server.clear_log();

    let uid = server.deliver("INBOX", mail("pushed", "Pushed"));
    eventually("the pushed message", || {
        (client.inbox().len() == 1).then_some(())
    })
    .await;
    server.set_flag("INBOX", uid, "\\Seen", true);
    eventually("the pushed flag", || {
        (client.thread("Pushed").unread_count == 0).then_some(())
    })
    .await;
    server.expunge("INBOX", uid);
    eventually("the pushed deletion", || {
        client.inbox().is_empty().then_some(())
    })
    .await;
    assert_eq!(server.commands("LOGIN"), 0);
    assert_eq!(server.commands("LIST"), 0);
    assert_eq!(server.commands("STATUS"), 0);
    assert_eq!(
        server.commands("SELECT"),
        server.commands("SELECT INBOX"),
        "only the inbox changed"
    );
}

#[tokio::test]
async fn an_idle_account_only_asks_for_status_and_reads_what_changed() {
    let server = MailServer::start().await;
    server.add_folder("Projects", None);
    let client = Client::connect_with(
        imap_config(&server),
        CoordinatorConfig {
            focused_status_interval: Duration::from_millis(40),
            ..quiet_config()
        },
    );
    client.sync_ok().await;
    is_idling(&server).await;
    server.clear_log();
    eventually("a few status rounds", || {
        (server.commands("STATUS Projects") >= 4).then_some(())
    })
    .await;
    let unexpected: Vec<String> = server
        .log()
        .into_iter()
        .filter(|line| {
            !["STATUS", "IDLE", "NOOP"]
                .iter()
                .any(|ok| line.starts_with(ok))
        })
        .collect();
    assert_eq!(unexpected, Vec::<String>::new());

    server.deliver("Projects", mail("filed", "Filed elsewhere"));
    eventually("the filed message", || {
        (client.done().len() == 1).then_some(())
    })
    .await;
    assert_eq!(server.commands("SELECT Archive"), 0);
    assert_eq!(server.commands("LOGIN"), 0);

    client
        .handle
        .set_power_focus(PowerFocusState::BackgroundAc)
        .await
        .expect("leave the app");
    tokio::time::sleep(Duration::from_millis(100)).await;
    server.clear_log();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        server.commands("STATUS"),
        0,
        "the background interval is longer"
    );
    server.deliver("INBOX", mail("background", "In the background"));
    eventually("push in the background", || {
        (client.inbox().len() == 1).then_some(())
    })
    .await;
}

#[tokio::test]
async fn push_resumes_after_a_lost_connection_and_after_sleep() {
    let server = MailServer::start().await;
    let (_dir, store, account_id) = open_store();
    let (wake_tx, wake_rx) = async_channel::bounded(4);
    let (events_tx, _events) = async_channel::unbounded();
    let driver =
        ImapSmtpConnector::new(imap_config(&server), auth()).with_sleep_wake_receiver(wake_rx);
    let (handle, _join) = AccountCoordinator::spawn(
        account_id,
        Box::new(driver),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        events_tx,
        quiet_config(),
    );
    handle.sync_now().await.expect("sync");
    is_idling(&server).await;
    let inbox_size = || store.count_mailbox_folders().expect("counts").active_inbox;

    server.drop_connections().await;
    server.deliver("INBOX", mail("reconnected", "Reconnected"));
    eventually("mail after a lost connection", || {
        (inbox_size() == 1).then_some(())
    })
    .await;
    let logins = server.commands("LOGIN");
    assert!(logins >= 2);

    wake_tx.send(()).await.expect("wake from sleep");
    eventually("a new sign-in after sleep", || {
        (server.commands("LOGIN") > logins).then_some(())
    })
    .await;
    server.deliver("INBOX", mail("woken", "Woken"));
    eventually("mail after sleep", || (inbox_size() == 2).then_some(())).await;
}

#[tokio::test]
async fn a_server_without_push_is_polled() {
    let server = MailServer::start_with(ServerOptions {
        has_idle: false,
        sync: SyncSupport::PlainUids,
        ..ServerOptions::default()
    })
    .await;
    let client = Client::connect_with(
        imap_config(&server),
        CoordinatorConfig {
            focused_poll_interval: Duration::from_millis(40),
            ..quiet_config()
        },
    );
    client.sync_ok().await;
    server.deliver("INBOX", mail("polled", "Polled"));
    eventually("the polled message", || {
        (client.inbox().len() == 1).then_some(())
    })
    .await;
    assert_eq!(server.commands("IDLE"), 0);
    assert_eq!(server.commands("LOGIN"), 1, "the connection is kept");
}

// ---------------------------------------------------------------------------
// Folder names (ACT-022)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn korean_folders_below_an_inbox_namespace_are_named_filed_and_used() {
    let server = MailServer::start_empty(ServerOptions {
        delimiter: '.',
        namespace: Some("INBOX."),
        ..ServerOptions::default()
    })
    .await;
    // 보낸편지함, 임시보관함, 휴지통, 스팸편지함, 프로젝트, 프로젝트 / 2026
    let [sent, drafts, trash, spam, projects] = [
        "INBOX.&vPSwuNO4ycDVaA-",
        "INBOX.&x4TC3Lz0rQDVaA-",
        "INBOX.&1zTJwNG1-",
        "INBOX.&wqTTONO4ycDVaA-",
        "INBOX.&1QS4XMgd0rg-",
    ];
    for folder in [sent, drafts, trash, spam, projects] {
        server.add_folder(folder, None);
    }
    let nested = format!("{projects}.2026");
    server.add_folder(&nested, None);
    server.deliver(&nested, mail("filed", "Filed"));
    server.deliver("INBOX", mail("new", "New"));
    let client = Client::connect(&server);
    client.sync_ok().await;

    let described: Vec<(String, Option<SystemRole>)> = [sent, drafts, trash, spam, projects]
        .iter()
        .map(|name| {
            let folder = client.folder(name);
            (folder.display_name, folder.system_role)
        })
        .collect();
    let expected = [
        ("보낸편지함", Some(SystemRole::Sent)),
        ("임시보관함", Some(SystemRole::Drafts)),
        ("휴지통", Some(SystemRole::Trash)),
        ("스팸편지함", Some(SystemRole::Spam)),
        ("프로젝트", None),
    ]
    .map(|(name, role)| (name.to_string(), role));
    assert_eq!(described, expected);
    let year = client.folder(&nested);
    assert_eq!(year.display_name, "2026");
    assert_eq!(year.path.parents, ["프로젝트"]);
    assert_eq!(year.path.delimiter, Some('.'));
    assert_eq!(client.in_folder(FolderScope::Collection(year.id)).len(), 1);

    let thread_id = client.thread("New").id;
    client
        .store
        .mark_done_archive(client.account_id, thread_id)
        .expect("mark done");
    client.flush().await;
    assert_eq!(server.count("INBOX.Archive"), 1, "below the namespace");
    let archive = client.folder("INBOX.Archive");
    assert_eq!(archive.system_role, Some(SystemRole::Archive));
    assert_eq!(client.done().len(), 2);
    client
        .store
        .move_thread(client.account_id, thread_id, year.id, None)
        .expect("move to a Korean folder");
    client.flush().await;
    assert_eq!(server.count(&nested), 2, "the wire name is used");
    client
        .store
        .move_to_trash(client.account_id, thread_id)
        .expect("trash");
    client.flush().await;
    assert_eq!(server.count(trash), 1);
    client.queue_send("sent", "Sent");
    client.flush().await;
    assert_eq!(server.count(sent), 1);
}

#[tokio::test]
async fn a_dot_in_a_folder_name_is_only_a_separator_where_the_server_says_so() {
    let server = MailServer::start_empty(ServerOptions::default()).await;
    server.add_folder("Clients/Acme v1.2", None);
    server.add_folder("Gesendete Objekte", None);
    server.add_folder("Work/Sent", None);
    let client = Client::connect(&server);
    client.sync_ok().await;
    let versioned = client.folder("Clients/Acme v1.2");
    assert_eq!(versioned.display_name, "Acme v1.2");
    assert_eq!(versioned.path.parents, ["Clients"]);
    let sent = client.folder("Gesendete Objekte");
    assert_eq!(sent.system_role, Some(SystemRole::Sent));
    assert_eq!(client.folder("Work/Sent").system_role, None);
    assert_eq!(server.commands("NAMESPACE"), 0);
}

// ---------------------------------------------------------------------------
// Trust (ACT-023)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn imap_and_smtp_give_a_certificate_the_same_verdict() {
    let server = MailServer::start().await;
    let trusting = Client::connect(&server);
    trusting.sync_ok().await;
    trusting.queue_send("trusted", "Trusted");
    trusting.flush().await;
    assert_eq!(server.sent().len(), 1);

    let mut untrusted = imap_config(&server);
    untrusted.custom_ca_der = None;
    let client = Client::connect_with(untrusted, quiet_config());
    let state = client.sync().await;
    assert!(
        matches!(&state, SyncState::Backoff { reason, .. } if reason.contains("certificate")),
        "IMAP: {state:?}"
    );
    client.queue_send("untrusted", "Untrusted");
    client.handle.flush_outbox().await.expect("flush");
    let pause = eventually("SMTP to be refused", || {
        client.store.outbox_pause(client.account_id).expect("pause")
    })
    .await;
    assert!(
        pause.reason.contains("certificate"),
        "SMTP: {}",
        pause.reason
    );
    assert_eq!(server.sent().len(), 1);
}

#[tokio::test]
async fn coordinator_emits_determinate_sync_and_backfill_progress_until_idle() {
    let server = MailServer::start().await;
    deliver_many(&server, 40);
    for i in 0..10 {
        server.deliver(
            "Archive",
            mail(&format!("arch-{i:02}"), &format!("Archived {i:02}")),
        );
    }

    let mut imap = imap_config(&server);
    imap.eager_body_messages = 10;
    let mut cfg = quiet_config();
    cfg.backfill_window_messages = 15;
    cfg.backfill_pause = Duration::from_millis(5);

    let client = Client::connect_with(imap, cfg);
    client.handle.sync_now().await.expect("start sync");

    let mut progress_events = Vec::new();
    let mut saw_backfill_progress = false;
    let mut ended_idle_after_backfill = false;

    client
        .wait_for_event("sync and backfill progress until idle", |event| {
            let DirtyEvent::SyncStatusChanged { state, .. } = event else {
                return false;
            };
            match state {
                SyncState::Syncing {
                    progress: Some(progress),
                } => {
                    if progress.total_messages == Some(40) && progress.synced_messages > 10 {
                        saw_backfill_progress = true;
                    }
                    progress_events.push(progress.clone());
                    false
                }
                SyncState::Idle if saw_backfill_progress && client.message_count() == 50 => {
                    ended_idle_after_backfill = true;
                    true
                }
                _ => false,
            }
        })
        .await;

    assert_eq!(
        client.message_count(),
        50,
        "all 40 inbox + 10 archive messages synced"
    );
    assert!(
        !progress_events.is_empty(),
        "expected determinate SyncProgress updates during sync and backfill"
    );
    assert!(
        progress_events.iter().any(|p| p.folders_total >= 2),
        "expected multi-folder progress: {progress_events:?}"
    );
    assert!(
        progress_events
            .iter()
            .any(|p| p.total_messages == Some(40) && p.fraction().is_some()),
        "expected determinate message fraction for Inbox: {progress_events:?}"
    );
    assert!(
        saw_backfill_progress,
        "expected backfill progress beyond initial 10-message window: {progress_events:?}"
    );
    assert!(
        progress_events
            .iter()
            .any(|p| p.total_messages == Some(40) && p.synced_messages == 40),
        "expected backfill to reach 40/40: {progress_events:?}"
    );
    assert!(
        ended_idle_after_backfill,
        "expected SyncState::Idle after backfill finished"
    );
}

#[tokio::test]
async fn calendar_only_coordinator_syncs_calendars_without_mail_and_upgrades_live() {
    use chrono::Utc;
    use pigeon_core::model::{
        Account, AccountSettings, CalendarCapabilities, ProviderCapabilities, ProviderKind,
        SyncCursor,
    };
    use pigeon_store::{MemoryCredentialVault, PimStore, StoreConfig};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("PROPFIND"))
        .and(path("/caldav/v2/calonly%40gmail.com/user"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("content-type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/caldav/v2/calonly@gmail.com/user</D:href>
    <D:propstat>
      <D:prop>
        <D:current-user-principal><D:href>/caldav/v2/calonly@gmail.com/user</D:href></D:current-user-principal>
        <C:calendar-home-set><D:href>/caldav/v2/calonly@gmail.com/</D:href></C:calendar-home-set>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#,
                ),
        )
        .mount(&server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path("/caldav/v2/calonly@gmail.com/user"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("content-type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/caldav/v2/calonly@gmail.com/user</D:href>
    <D:propstat>
      <D:prop>
        <C:calendar-home-set><D:href>/caldav/v2/calonly@gmail.com/</D:href></C:calendar-home-set>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#,
                ),
        )
        .mount(&server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path("/caldav/v2/calonly@gmail.com/"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("content-type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/caldav/v2/calonly@gmail.com/events/</D:href>
    <D:propstat>
      <D:prop>
        <D:resourcetype><D:collection/><C:calendar/></D:resourcetype>
        <D:displayname>Primary</D:displayname>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#,
                ),
        )
        .mount(&server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path("/caldav/v2/calonly@gmail.com/events/"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("content-type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/caldav/v2/calonly@gmail.com/events/</D:href>
    <D:propstat>
      <D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#,
                ),
        )
        .mount(&server)
        .await;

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
            primary_email: "calonly@gmail.com".to_string(),
            display_name: "Cal Only".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings {
                mail_enabled: false,
                ..AccountSettings::default()
            },
            created_at: Utc::now(),
        })
        .expect("upsert account");

    let caldav = CalDavConfig::bearer(
        format!("{}/caldav/v2/calonly%40gmail.com/user", server.uri()),
        "ya29.calonly",
    )
    .with_insecure_http(true);
    let calendar = CoordinatorCalendar {
        connector: Box::new(
            CalDavConnector::new(caldav, account_id, "calonly@gmail.com")
                .expect("CalDAV connector"),
        ),
        store: Arc::new(PimStoreCalendarAdapter::new(store.clone())),
    };
    let mail_store = Arc::new(InMemoryConnectorStore::new());
    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let (handle, _join) = AccountCoordinator::spawn_connection(
        account_id,
        CoordinatorConnection {
            driver: None,
            calendar: Some(calendar),
            forgets_sync_cursor: false,
        },
        mail_store.clone(),
        dirty_tx,
        CoordinatorConfig::default(),
    );

    handle.sync_now().await.expect("send SyncNow");
    recv_state(&dirty_rx, |state| *state == SyncState::Idle).await;

    let synced_cals = store
        .list_calendars(Some(account_id))
        .expect("list calendars");
    assert_eq!(synced_cals.len(), 1);
    assert_eq!(synced_cals[0].display_name, "Primary");
    assert!(
        mail_store
            .thread_by_remote_id(account_id, "fake-t1")
            .is_none(),
        "calendar-only coordinator must not sync mail"
    );

    // Live upgrade: attach a mail driver via reconfigure and verify mail arrives cleanly.
    handle
        .reconfigure(working_connection())
        .await
        .expect("reconfigure to add mail");
    recv_state(&dirty_rx, |state| *state == SyncState::Idle).await;
    assert!(
        mail_store
            .thread_by_remote_id(account_id, "fake-t1")
            .is_some()
    );
}

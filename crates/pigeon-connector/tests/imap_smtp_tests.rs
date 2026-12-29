mod support;

use std::time::Duration;

use imap_codec::imap_types::core::{Tag, Vec1};
use imap_codec::imap_types::extensions::uidplus::{UidElement, UidSet};
use imap_codec::imap_types::response::{Code, Status};
use imap_next::client::{
    Client as ImapNextClient, Event as ImapEvent, Options as ImapClientOptions,
};
use pigeon_connector::imap_smtp::{
    ImapServerCapabilities, ListedMailbox, PersonalNamespace, SansIoClientDriver, SentDedupTracker,
    SyncTier, build_condstore_fetch_command, build_idle_command, build_select_command,
    decode_mailbox_name, describe_folders, encode_mailbox_name, expand_uid_set,
    extract_select_data, extract_status_copyuid, pre_seeded_auto_save_behavior,
};
use pigeon_core::model::{
    AutoSaveSentBehavior, EmailAddress, ImapFolderCursor, OutboxOp, OutboxStatus, SystemRole,
};
use pigeon_store::{DraftSaveRequest, FolderScope};
use support::imap_server::{MailServer, ServerOptions, SyncSupport};
use support::{Client, ME, Mail, eventually, imap_config, mail, quiet_config};

// ---------------------------------------------------------------------------
// 1. Socket-Free Sans-I/O imap-codec / imap-next State-Machine Tests
// ---------------------------------------------------------------------------

#[test]
fn sans_io_qresync_select_parses_vanished_earlier_and_highest_modseq() {
    let caps = ImapServerCapabilities {
        imap4rev1: true,
        condstore: true,
        qresync: true,
        enable: true,
        ..Default::default()
    };

    let cursor = ImapFolderCursor {
        uid_validity: 42,
        uid_next: 100,
        highest_modseq: Some(9001),
        min_synced_uid: Some(1),
    };
    assert_eq!(caps.select_sync_tier(Some(&cursor)), SyncTier::QResync);

    let mut driver = SansIoClientDriver::new(ImapNextClient::new(ImapClientOptions::default()));
    driver.feed_bytes(
        b"* OK [CAPABILITY IMAP4rev1 CONDSTORE QRESYNC ENABLE IDLE MOVE UIDPLUS] ready\r\n",
    );
    let ev = driver.next_event().expect("greeting");
    assert!(matches!(ev, ImapEvent::GreetingReceived { .. }));

    let cmd = build_select_command("INBOX", SyncTier::QResync, Some(&cursor)).expect("select cmd");
    let wire = driver.send_command_and_drain(cmd);
    let wire_str = String::from_utf8_lossy(&wire);
    assert!(
        wire_str.contains("QRESYNC (42 9001)"),
        "expected QRESYNC select wire bytes, got: {wire_str}"
    );

    driver.feed_bytes(
        b"* 3 EXISTS\r\n\
          * OK [UIDVALIDITY 42] ok\r\n\
          * OK [UIDNEXT 105] ok\r\n\
          * OK [HIGHESTMODSEQ 9055] ok\r\n\
          * VANISHED (EARLIER) 10:12,15\r\n\
          A1 OK [READ-WRITE] SELECT completed\r\n",
    );

    let mut meta = pigeon_connector::imap_smtp::SelectMetadata::default();
    let mut saw_ok = false;
    while let Some(event) = driver.next_event() {
        match event {
            ImapEvent::DataReceived { data } => extract_select_data(&data, &mut meta),
            ImapEvent::StatusReceived { status } => {
                if let Status::Untagged(body) = &status {
                    if let Some(code) = &body.code {
                        meta.apply_code(code);
                    }
                } else if matches!(status, Status::Tagged(_)) {
                    saw_ok = true;
                    break;
                }
            }
            _ => {}
        }
    }

    assert!(saw_ok);
    assert_eq!(meta.uid_validity, Some(42));
    assert_eq!(meta.uid_next, Some(105));
    assert_eq!(meta.highest_modseq, Some(9055));
    assert_eq!(meta.vanished, [(10, 12), (15, 15)]);
}

#[test]
fn sans_io_condstore_and_basic_uid_fallback_cascade() {
    let cursor = ImapFolderCursor {
        uid_validity: 7,
        uid_next: 50,
        highest_modseq: Some(333),
        min_synced_uid: Some(1),
    };

    let condstore_caps = ImapServerCapabilities {
        imap4rev1: true,
        condstore: true,
        qresync: false,
        ..Default::default()
    };
    assert_eq!(
        condstore_caps.select_sync_tier(Some(&cursor)),
        SyncTier::CondStore
    );

    let mut driver = SansIoClientDriver::new(ImapNextClient::new(ImapClientOptions::default()));
    driver.feed_bytes(b"* OK ready\r\n");
    let _ = driver.next_event();

    let sel_wire = driver.send_command_and_drain(
        build_select_command("INBOX", SyncTier::CondStore, Some(&cursor)).expect("select"),
    );
    assert!(String::from_utf8_lossy(&sel_wire).contains("(CONDSTORE)"));

    let fetch_wire =
        driver.send_command_and_drain(build_condstore_fetch_command(333).expect("condstore fetch"));
    assert!(String::from_utf8_lossy(&fetch_wire).contains("CHANGEDSINCE 333"));

    let basic_caps = ImapServerCapabilities {
        imap4rev1: true,
        condstore: false,
        qresync: false,
        ..Default::default()
    };
    assert_eq!(
        basic_caps.select_sync_tier(Some(&cursor)),
        SyncTier::BasicUidWindow
    );
}

#[test]
fn sans_io_idle_accept_and_done_cancellation_roundtrip() {
    let mut driver = SansIoClientDriver::new(ImapNextClient::new(ImapClientOptions::default()));
    driver.feed_bytes(b"* OK ready\r\n");
    let _ = driver.next_event();

    let idle_wire = driver.send_command_and_drain(build_idle_command());
    assert!(String::from_utf8_lossy(&idle_wire).contains("IDLE\r\n"));

    driver.feed_bytes(b"+ idling\r\n");
    let mut accepted = false;
    while let Some(ev) = driver.next_event() {
        if matches!(ev, ImapEvent::IdleAccepted { .. }) {
            accepted = true;
            break;
        }
    }
    assert!(accepted, "server continuation must enter IDLE state");

    let done_wire = driver.cancel_idle_and_drain();
    assert_eq!(done_wire, b"DONE\r\n");

    driver.feed_bytes(b"A1 OK IDLE terminated\r\n");
    let mut saw_done_ok = false;
    while let Some(ev) = driver.next_event() {
        if matches!(
            ev,
            ImapEvent::StatusReceived {
                status: Status::Tagged(_)
            }
        ) {
            saw_done_ok = true;
            break;
        }
    }
    assert!(saw_done_ok);
}

#[test]
fn sans_io_copyuid_expansion() {
    let src = UidSet(
        Vec1::try_from(vec![UidElement::Range(
            std::num::NonZeroU32::new(10).unwrap(),
            std::num::NonZeroU32::new(12).unwrap(),
        )])
        .unwrap(),
    );
    let dst = UidSet(
        Vec1::try_from(vec![UidElement::Range(
            std::num::NonZeroU32::new(100).unwrap(),
            std::num::NonZeroU32::new(102).unwrap(),
        )])
        .unwrap(),
    );
    let code = Code::CopyUid {
        uid_validity: std::num::NonZeroU32::new(77).unwrap(),
        source: src,
        destination: dst,
    };
    let status = Status::ok(Some(Tag::try_from("A1").unwrap()), Some(code), "Moved").unwrap();
    let parsed = extract_status_copyuid(&status).expect("copyuid");
    assert_eq!(parsed.uid_validity, 77);
    assert_eq!(parsed.pairs(), vec![(10, 100), (11, 101), (12, 102)]);
    assert_eq!(expand_uid_set(&parsed.source_uids), vec![10, 11, 12]);
}

#[test]
fn sent_dedup_tracker_pre_seeded_hosts_two_miss_lock_and_120s_self_healing() {
    assert_eq!(
        pre_seeded_auto_save_behavior("smtp.gmail.com"),
        AutoSaveSentBehavior::KnownAutoSaves
    );
    assert_eq!(
        pre_seeded_auto_save_behavior("smtp.office365.com"),
        AutoSaveSentBehavior::KnownAutoSaves
    );
    assert_eq!(
        pre_seeded_auto_save_behavior("smtp.fastmail.com"),
        AutoSaveSentBehavior::KnownAutoSaves
    );
    assert_eq!(
        pre_seeded_auto_save_behavior("smtp.mail.me.com"),
        AutoSaveSentBehavior::KnownAutoSaves
    );
    assert_eq!(
        pre_seeded_auto_save_behavior("mail.selfhosted.example"),
        AutoSaveSentBehavior::Unknown
    );

    let mut tracker =
        SentDedupTracker::for_smtp_host("mail.selfhosted.example", Duration::from_secs(120));
    assert_eq!(tracker.behavior(), AutoSaveSentBehavior::Unknown);

    // 1st probe miss must NOT lock KnownRequiresAppend yet!
    tracker.record_probe_missed();
    assert_eq!(tracker.behavior(), AutoSaveSentBehavior::Unknown);

    let now = tokio::time::Instant::now();
    tracker.record_client_append("<m1@self.example>", 501, now);

    // Delayed server auto-save arrives within 120s -> self-heals & expunges 501!
    let to_expunge = tracker.evaluate_self_healing_duplicates(
        &[("<m1@self.example>".to_string(), vec![501, 502])],
        now + Duration::from_secs(30),
    );
    assert_eq!(to_expunge, vec![501]);
    assert_eq!(tracker.behavior(), AutoSaveSentBehavior::KnownAutoSaves);

    // Separate tracker experiencing 2 consecutive misses locks KnownRequiresAppend:
    let mut tracker2 =
        SentDedupTracker::for_smtp_host("mail.dovecot.local", Duration::from_secs(120));
    tracker2.record_probe_missed();
    assert_eq!(tracker2.behavior(), AutoSaveSentBehavior::Unknown);
    tracker2.record_probe_missed();
    assert_eq!(
        tracker2.behavior(),
        AutoSaveSentBehavior::KnownRequiresAppend
    );
}

// ---------------------------------------------------------------------------
// 2. Folder names and roles
// ---------------------------------------------------------------------------

#[test]
fn mailbox_names_convert_between_the_wire_and_readable_text() {
    for (wire, name) in [
        ("INBOX", "INBOX"),
        ("&vPSwuNO4ycDVaA-", "보낸편지함"),
        ("&1QS4XMgd0rg- 2026", "프로젝트 2026"),
        ("R&-D", "R&D"),
        ("Entw&APw-rfe", "Entwürfe"),
        ("&2D3eAA-", "😀"),
        ("&,ww-&-", "，&"),
    ] {
        assert_eq!(decode_mailbox_name(wire), name, "{wire}");
    }
    for name in ["보낸편지함", "R&D 연구/개발", "Entwürfe", "😀 fun", "plain"] {
        assert_eq!(decode_mailbox_name(&encode_mailbox_name(name)), name);
    }
    assert_eq!(encode_mailbox_name("보낸편지함"), "&vPSwuNO4ycDVaA-");
    for broken in ["R&D", "&!!-", "&AA-"] {
        assert_eq!(decode_mailbox_name(broken), broken, "shown as it is");
    }
}

fn listed(wire_name: &str, special_use: Option<SystemRole>) -> ListedMailbox {
    ListedMailbox {
        wire_name: wire_name.to_string(),
        delimiter: Some('/'),
        special_use,
        is_selectable: true,
    }
}

#[test]
fn each_role_goes_to_one_folder_and_special_use_decides_first() {
    let mut gmail = vec![
        listed("INBOX", None),
        listed("[Gmail]", None),
        listed("[Gmail]/전체보관함", Some(SystemRole::AllMail)),
        listed("[Gmail]/스팸함", None),
        listed("Trash", None),
        listed("[Gmail]/휴지통", Some(SystemRole::Trash)),
        listed("Work/Archive", None),
        listed("Sent Items", None),
        listed("Sent", None),
    ];
    gmail[1].is_selectable = false;
    let roles: Vec<(String, Option<SystemRole>)> =
        describe_folders(&gmail, &PersonalNamespace::default())
            .into_iter()
            .map(|folder| (folder.remote_id, folder.system_role))
            .collect();
    let expected = [
        ("INBOX", Some(SystemRole::Inbox)),
        ("[Gmail]/전체보관함", Some(SystemRole::AllMail)),
        ("[Gmail]/스팸함", Some(SystemRole::Spam)),
        ("Trash", None),
        ("[Gmail]/휴지통", Some(SystemRole::Trash)),
        ("Work/Archive", None),
        ("Sent Items", None),
        ("Sent", Some(SystemRole::Sent)),
    ]
    .map(|(name, role)| (name.to_string(), role));
    assert_eq!(roles, expected);
}

// ---------------------------------------------------------------------------
// 3. Sending and drafts, through the coordinator
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_message_is_sent_once_even_when_filing_its_copy_has_to_wait() {
    let server = MailServer::start().await;
    let client = Client::connect(&server);
    client.sync_ok().await;
    server.refuse_with("APPEND", "[UNAVAILABLE] try later", 8);
    client.queue_send("once", "Once");
    client.handle.flush_outbox().await.expect("flush");
    let waiting = eventually("the copy to wait", || {
        client
            .store
            .list_pending_mail_outbox(client.account_id)
            .expect("outbox")
            .pop()
            .filter(|change| change.status == OutboxStatus::Paused)
    })
    .await;
    assert!(matches!(
        waiting.op,
        OutboxOp::SendMessage {
            smtp_transmitted: true,
            ..
        }
    ));

    client.outbox_empties().await;
    assert_eq!(server.sent().len(), 1);
    assert_eq!(server.count("Sent"), 1);
    assert_eq!(client.failed_changes(), 0);
    client.sync_ok().await;
    assert_eq!(
        client.message_count(),
        1,
        "the copy in Sent is this message"
    );
    assert_eq!(server.body_fetches(), 0);
}

#[tokio::test]
async fn a_sent_message_does_not_come_back_when_its_copy_is_refused() {
    let server = MailServer::start().await;
    let client = Client::connect(&server);
    client.sync_ok().await;
    server.refuse("APPEND", 1);
    client.queue_send("over-quota", "Over quota");
    client.flush().await;
    assert_eq!(server.sent().len(), 1);
    assert_eq!(client.failed_changes(), 0);
    assert_eq!(
        client.in_folder(FolderScope::Role(SystemRole::Sent)).len(),
        1
    );
}

#[tokio::test]
async fn sent_holds_one_copy_whoever_saves_it() {
    // The server saves its own copy, shortly after the first look.
    let server = MailServer::start_with(ServerOptions {
        saves_sent_after: Some(Duration::from_millis(30)),
        ..ServerOptions::default()
    })
    .await;
    let mut config = imap_config(&server);
    config.auto_save_sent_override = None;
    config.sent_probe_delays = [Duration::from_millis(60); 3];
    let client = Client::connect_with(config.clone(), quiet_config());
    client.sync_ok().await;
    client.queue_send("saved", "Saved by the server");
    client.flush().await;
    assert_eq!(server.count("Sent"), 1);
    assert_eq!(server.commands("APPEND"), 0);

    // The server saves its own copy long after Pigeon gave up waiting for it.
    let server = MailServer::start().await;
    let mut config = imap_config(&server);
    config.auto_save_sent_override = None;
    let client = Client::connect_with(config, quiet_config());
    client.sync_ok().await;
    client.queue_send("late", "Saved late");
    client.flush().await;
    let own_copy = server.uids("Sent");
    assert_eq!(own_copy.len(), 1);
    let raw = server.raw("Sent", own_copy[0]);
    let late_copy = server.deliver("Sent", raw);
    client.sync_ok().await;
    assert_eq!(server.uids("Sent"), [late_copy]);
    client.sync_ok().await;
    assert_eq!(client.message_count(), 1);
}

fn draft_request(client: &Client, text: &str) -> DraftSaveRequest {
    let raw = Mail {
        id: "draft",
        subject: "Draft",
        body: text,
        from: ME,
        ..Mail::default()
    }
    .build();
    let blob = client
        .store
        .blobs()
        .write_raw_eml(client.account_id, &raw)
        .expect("store draft");
    DraftSaveRequest {
        account_id: client.account_id,
        draft_message_id: None,
        thread_id: None,
        remote_draft_id: None,
        from: EmailAddress::new(None::<String>, ME),
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: "Draft".to_string(),
        snippet: text.to_string(),
        raw_eml_relpath: blob.relpath,
        now: chrono::Utc::now(),
    }
}

#[tokio::test]
async fn a_draft_has_one_version_here_and_on_the_server() {
    let old_server = ServerOptions {
        sync: SyncSupport::PlainUids,
        has_uidplus: false,
        ..ServerOptions::default()
    };
    for options in [ServerOptions::default(), old_server] {
        let server = MailServer::start_with(options).await;
        let client = Client::connect(&server);
        client.sync_ok().await;
        let saved = client
            .store
            .save_draft(draft_request(&client, "first words"))
            .expect("save draft");
        client.flush().await;
        client
            .store
            .save_draft(DraftSaveRequest {
                draft_message_id: Some(saved.draft_message_id),
                ..draft_request(&client, "second thoughts")
            })
            .expect("save draft again");
        client.flush().await;
        assert_eq!(server.live_count("Drafts"), 1);
        client.sync_ok().await;
        assert_eq!(client.message_count(), 1);

        client
            .store
            .delete_draft(client.account_id, saved.draft_message_id, None)
            .expect("delete draft");
        client.flush().await;
        client.sync_ok().await;
        assert_eq!(server.live_count("Drafts"), 0);
        assert_eq!(client.message_count(), 0);
    }
}

#[tokio::test]
async fn a_draft_edited_on_another_device_shows_its_new_text() {
    let server = MailServer::start().await;
    let version = |text| {
        Mail {
            id: "shared-draft",
            subject: "Shared draft",
            body: text,
            from: ME,
            ..Mail::default()
        }
        .build()
    };
    let old = server.deliver_with_flags("Drafts", version("old text"), &["\\Draft"]);
    server.deliver("INBOX", mail("other", "Other"));
    let client = Client::connect(&server);
    client.sync_ok().await;
    server.expunge("Drafts", old);
    server.deliver_with_flags("Drafts", version("new text"), &["\\Draft"]);
    client.sync_ok().await;

    let drafts = client.in_folder(FolderScope::Role(SystemRole::Drafts));
    assert_eq!(drafts.len(), 1);
    let detail = client.detail(drafts[0].id);
    assert_eq!(detail.messages.len(), 1);
    assert!(detail.messages[0].plain_search_text.contains("new text"));
}

#[tokio::test]
async fn trashing_reply_draft_and_unsynced_local_draft_moves_copies_to_trash() {
    let server = MailServer::start().await;
    server.deliver(
        "INBOX",
        Mail {
            id: "orig-1",
            subject: "Quarterly Plan",
            body: "Original message",
            ..Mail::default()
        }
        .build(),
    );
    server.deliver_with_flags(
        "Drafts",
        Mail {
            id: "reply-draft-1",
            subject: "Re: Quarterly Plan",
            body: "Reply draft body",
            from: ME,
            in_reply_to: Some("orig-1"),
            ..Mail::default()
        }
        .build(),
        &["\\Draft"],
    );

    let client = Client::connect(&server);
    client.sync_ok().await;

    let inbox_threads = client.inbox();
    assert_eq!(inbox_threads.len(), 1);
    let reply_thread_id = inbox_threads[0].id;
    assert_eq!(
        client
            .in_folder(FolderScope::Role(SystemRole::Drafts))
            .len(),
        1
    );

    client
        .store
        .move_to_trash(client.account_id, reply_thread_id)
        .expect("trash thread with reply draft");
    assert!(client.inbox().is_empty());
    assert!(
        client
            .in_folder(FolderScope::Role(SystemRole::Drafts))
            .is_empty()
    );
    assert_eq!(client.in_folder(FolderScope::Trash).len(), 1);

    client.flush().await;
    client.sync_ok().await;
    assert_eq!(server.live_count("INBOX"), 0);
    assert_eq!(server.live_count("Drafts"), 0);
    assert_eq!(server.live_count("Trash"), 2);
    assert!(
        client
            .in_folder(FolderScope::Role(SystemRole::Drafts))
            .is_empty()
    );
    assert_eq!(client.in_folder(FolderScope::Trash).len(), 1);

    let saved = client
        .store
        .save_draft(draft_request(&client, "unsynced local draft"))
        .expect("save local draft");
    client
        .store
        .move_to_trash(client.account_id, saved.thread_id)
        .expect("trash unsynced local draft immediately");
    assert!(
        client
            .in_folder(FolderScope::Role(SystemRole::Drafts))
            .is_empty()
    );
    assert_eq!(client.in_folder(FolderScope::Trash).len(), 2);

    client.flush().await;
    client.sync_ok().await;
    assert_eq!(server.live_count("Drafts"), 0);
    assert_eq!(server.live_count("Trash"), 3);
    assert!(
        client
            .in_folder(FolderScope::Role(SystemRole::Drafts))
            .is_empty()
    );
    assert_eq!(client.in_folder(FolderScope::Trash).len(), 2);
    let counts = client.store.count_mailbox_folders().expect("counts");
    assert_eq!(counts.drafts, 0);
    assert_eq!(counts.trash, 2);
}

#[tokio::test]
async fn untrashing_standalone_and_reply_drafts_restores_drafts_to_drafts_not_inbox() {
    let server = MailServer::start().await;
    server.deliver_with_flags(
        "Drafts",
        Mail {
            id: "standalone-draft-1",
            subject: "Standalone IMAP Draft",
            body: "Draft only",
            from: ME,
            ..Mail::default()
        }
        .build(),
        &["\\Draft"],
    );
    server.deliver(
        "INBOX",
        Mail {
            id: "mixed-orig-1",
            subject: "Roadmap",
            body: "Original inbox message",
            ..Mail::default()
        }
        .build(),
    );
    server.deliver_with_flags(
        "Drafts",
        Mail {
            id: "mixed-reply-draft-1",
            subject: "Re: Roadmap",
            body: "Reply draft body",
            from: ME,
            in_reply_to: Some("mixed-orig-1"),
            ..Mail::default()
        }
        .build(),
        &["\\Draft"],
    );

    let client = Client::connect(&server);
    client.sync_ok().await;

    let mixed_tid = client.inbox()[0].id;
    let standalone_tid = client
        .in_folder(FolderScope::Role(SystemRole::Drafts))
        .into_iter()
        .find(|t| t.id != mixed_tid)
        .expect("standalone draft thread")
        .id;

    // 1. Standalone draft: trash -> flush -> untrash(false) -> flush -> sync.
    client
        .store
        .move_to_trash(client.account_id, standalone_tid)
        .expect("trash standalone");
    client.flush().await;
    assert_eq!(server.live_count("Trash"), 1);
    assert_eq!(server.live_count("Drafts"), 1);

    client
        .store
        .untrash_thread(client.account_id, standalone_tid, false)
        .expect("untrash standalone");
    client.flush().await;
    client.sync_ok().await;

    assert_eq!(server.live_count("Drafts"), 2);
    assert_eq!(server.live_count("Trash"), 0);
    assert_eq!(server.live_count("INBOX"), 1);
    let standalone_summary = client
        .store
        .get_thread_summary(standalone_tid)
        .expect("summary")
        .expect("exists");
    assert!(!standalone_summary.in_inbox);
    assert!(!standalone_summary.in_trash_only);
    assert!(!standalone_summary.is_done_archived);

    // 2. Mixed INBOX + reply draft: trash -> flush -> untrash(true) -> flush -> sync.
    client
        .store
        .move_to_trash(client.account_id, mixed_tid)
        .expect("trash mixed");
    client.flush().await;
    assert_eq!(server.live_count("INBOX"), 0);
    assert_eq!(server.live_count("Drafts"), 1);
    assert_eq!(server.live_count("Trash"), 2);

    client
        .store
        .untrash_thread(client.account_id, mixed_tid, true)
        .expect("untrash mixed");
    client.flush().await;
    client.sync_ok().await;

    assert_eq!(server.live_count("INBOX"), 1);
    assert_eq!(server.live_count("Drafts"), 2);
    assert_eq!(server.live_count("Trash"), 0);
    let counts = client.store.count_mailbox_folders().expect("final counts");
    assert_eq!(counts.active_inbox, 1);
    assert_eq!(counts.drafts, 2);
    assert_eq!(counts.trash, 0);
}

#[tokio::test]
async fn untrashing_sent_message_and_followup_draft_restores_sent_and_drafts() {
    let server = MailServer::start().await;
    server.deliver_with_flags(
        "Sent",
        Mail {
            id: "sent-orig-1",
            subject: "Outbound Proposal",
            body: "Sent proposal body",
            from: ME,
            ..Mail::default()
        }
        .build(),
        &["\\Seen"],
    );
    server.deliver_with_flags(
        "Drafts",
        Mail {
            id: "sent-followup-draft-1",
            subject: "Re: Outbound Proposal",
            body: "Follow-up draft body",
            from: ME,
            in_reply_to: Some("sent-orig-1"),
            ..Mail::default()
        }
        .build(),
        &["\\Draft"],
    );

    let client = Client::connect(&server);
    client.sync_ok().await;

    let sent_threads = client.in_folder(FolderScope::Role(SystemRole::Sent));
    assert_eq!(sent_threads.len(), 1);
    let tid = sent_threads[0].id;
    assert_eq!(
        client
            .in_folder(FolderScope::Role(SystemRole::Drafts))
            .len(),
        1
    );

    client
        .store
        .move_to_trash(client.account_id, tid)
        .expect("trash sent+draft");
    client.flush().await;
    client.sync_ok().await;
    assert_eq!(server.live_count("Sent"), 0);
    assert_eq!(server.live_count("Drafts"), 0);
    assert_eq!(server.live_count("Trash"), 2);

    client
        .store
        .untrash_thread(client.account_id, tid, false)
        .expect("untrash sent+draft");
    client.flush().await;
    client.sync_ok().await;

    assert_eq!(server.live_count("Sent"), 1);
    assert_eq!(server.live_count("Drafts"), 1);
    assert_eq!(server.live_count("Archive"), 0);
    assert_eq!(server.live_count("Trash"), 0);
    assert_eq!(
        client
            .in_folder(FolderScope::Role(SystemRole::Sent))
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![tid]
    );
    assert_eq!(
        client
            .in_folder(FolderScope::Role(SystemRole::Drafts))
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![tid]
    );
}

#[tokio::test]
async fn offline_archive_undo_and_trash_undo_drain_sequentially_with_updated_uids() {
    use pigeon_connector::coordinator::CoordinatorConfig;
    use pigeon_core::model::{DirtyEvent, SyncState};
    use support::open_store;

    let server = MailServer::start().await;
    server.deliver("INBOX", mail("offline-arch-1", "Offline Archive Undo"));
    server.deliver("INBOX", mail("offline-trash-1", "Offline Trash Undo"));

    let (_dir, store, account_id) = open_store();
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

    let arch_tid = client.thread("Offline Archive Undo").id;
    let trash_tid = client.thread("Offline Trash Undo").id;

    // 1. Offline Archive -> enters backoff -> Undo (Reopen) queued -> server returns -> ends in INBOX.
    server.stop();
    client
        .store
        .mark_done_archive(account_id, arch_tid)
        .expect("archive offline");
    client
        .handle
        .flush_outbox()
        .await
        .expect("flush offline archive");
    client
        .wait_for_event("offline archive backoff", |e| {
            matches!(
                e,
                DirtyEvent::SyncStatusChanged {
                    state: SyncState::Backoff { .. },
                    ..
                }
            )
        })
        .await;
    client
        .store
        .reopen_to_inbox(account_id, arch_tid)
        .expect("undo archive offline");

    // 2. Offline Trash -> Undo (Untrash) queued back-to-back before flush -> drains sequentially -> ends in INBOX.
    client
        .store
        .move_to_trash(account_id, trash_tid)
        .expect("trash offline");
    client
        .store
        .untrash_thread(account_id, trash_tid, true)
        .expect("untrash offline");

    server.restart().await;
    client.outbox_empties().await;
    client.sync_ok().await;

    assert_eq!(server.live_count("INBOX"), 2);
    assert_eq!(server.live_count("Archive"), 0);
    assert_eq!(server.live_count("Trash"), 0);

    for tid in [arch_tid, trash_tid] {
        let summary = client
            .store
            .get_thread_summary(tid)
            .expect("summary")
            .expect("exists");
        assert!(summary.in_inbox);
        assert!(!summary.is_done_archived);
        assert!(!summary.in_trash_only);
    }
}

#[tokio::test]
async fn imap_sent_and_custom_folder_done_snooze_undo_and_reply_during_pending_trash() {
    use pigeon_connector::coordinator::CoordinatorConfig;
    use support::open_store;

    let server = MailServer::start().await;
    server.add_folder("Projects", None);
    server.deliver_with_flags(
        "Sent",
        Mail {
            id: "imap-sent-1",
            subject: "Sent Only IMAP",
            body: "Sent body",
            from: ME,
            ..Mail::default()
        }
        .build(),
        &["\\Seen"],
    );
    server.deliver(
        "Projects",
        Mail {
            id: "imap-proj-1",
            subject: "Project Plan",
            body: "Filed in custom folder",
            ..Mail::default()
        }
        .build(),
    );
    server.deliver(
        "INBOX",
        Mail {
            id: "imap-reply-orig",
            subject: "Active Conversation",
            body: "First message",
            ..Mail::default()
        }
        .build(),
    );

    let (_dir, store, account_id) = open_store();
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

    let inbox_col = client.folder("INBOX").id;
    let sent_col = client.folder("Sent").id;
    let proj_col = client.folder("Projects").id;

    let sent_tid = client.in_folder(FolderScope::Role(SystemRole::Sent))[0].id;
    let proj_tid = client.in_folder(FolderScope::Collection(proj_col))[0].id;
    let reply_tid = client.thread("Active Conversation").id;

    // 1. Sent-only: Done -> Undo keeps INBOX=1 (only Active Conversation) and Sent=1.
    client
        .store
        .mark_done_archive(account_id, sent_tid)
        .expect("done sent");
    client.flush().await;
    client
        .store
        .reopen_to_inbox(account_id, sent_tid)
        .expect("undo sent");
    client.flush().await;
    client.sync_ok().await;
    assert_eq!(server.live_count("Sent"), 1);
    assert_eq!(server.live_count("INBOX"), 1);
    assert_eq!(
        client.in_folder(FolderScope::Role(SystemRole::Sent)).len(),
        1
    );

    // 2. Sent-only: Snooze -> Undo keeps Sent in Sent and out of INBOX.
    for restore in [vec![sent_col], vec![inbox_col]] {
        client
            .store
            .snooze_thread(
                account_id,
                sent_tid,
                chrono::Utc::now() + chrono::Duration::hours(1),
                restore,
                chrono::Utc::now(),
            )
            .expect("snooze sent");
        client
            .store
            .unsnooze_thread(account_id, sent_tid)
            .expect("undo snooze sent");
        client.flush().await;
        client.sync_ok().await;
    }
    assert_eq!(server.live_count("Sent"), 1);
    assert_eq!(server.live_count("INBOX"), 1);

    // 3. Custom folder: Snooze -> Undo keeps Projects in Projects and out of INBOX.
    for restore in [vec![proj_col], vec![inbox_col]] {
        client
            .store
            .snooze_thread(
                account_id,
                proj_tid,
                chrono::Utc::now() + chrono::Duration::hours(1),
                restore,
                chrono::Utc::now(),
            )
            .expect("snooze projects");
        client
            .store
            .unsnooze_thread(account_id, proj_tid)
            .expect("undo snooze projects");
        client.flush().await;
        client.sync_ok().await;
    }
    assert_eq!(server.live_count("Projects"), 1);
    assert_eq!(server.live_count("INBOX"), 1);

    // 4. [P2-3] New reply arriving while Trash is pending is NOT moved to Trash on IMAP.
    server.stop();
    client
        .store
        .move_to_trash(account_id, reply_tid)
        .expect("offline trash");
    server.deliver(
        "INBOX",
        Mail {
            id: "imap-reply-new",
            subject: "Re: Active Conversation",
            body: "Reply while trash pending",
            in_reply_to: Some("imap-reply-orig"),
            ..Mail::default()
        }
        .build(),
    );
    server.restart().await;
    client.sync_ok().await;
    client.outbox_empties().await;
    client.sync_ok().await;

    assert_eq!(server.live_count("Trash"), 1);
    assert_eq!(server.live_count("INBOX"), 1);
    assert_eq!(server.live_count("Sent"), 1);
    assert_eq!(server.live_count("Projects"), 1);
    assert_eq!(client.inbox().len(), 1);
    assert_eq!(client.inbox()[0].id, reply_tid);
}

#[tokio::test]
async fn imap_chained_ops_with_auto_created_folders_and_refused_move() {
    use pigeon_connector::coordinator::CoordinatorConfig;
    use support::imap_server::ServerOptions;
    use support::{mail, open_store};

    async fn connect(server: &MailServer) -> (tempfile::TempDir, Client) {
        let (dir, store, account_id) = open_store();
        let client = Client::resume(
            store,
            account_id,
            imap_config(server),
            CoordinatorConfig {
                focused_poll_interval: Duration::from_millis(60),
                ..quiet_config()
            },
        );
        client.sync_ok().await;
        (dir, client)
    }

    // 1. No Archive folder yet: offline Done -> Trash auto-creates Archive then moves to Trash.
    {
        let server = MailServer::start_empty(ServerOptions::default()).await;
        server.add_folder("Trash", Some("\\Trash"));
        server.deliver("INBOX", mail("a1", "No Archive Done Trash"));
        let (_dir, client) = connect(&server).await;
        let tid = client.thread("No Archive Done Trash").id;
        server.stop();
        client
            .store
            .mark_done_archive(client.account_id, tid)
            .expect("done");
        client
            .store
            .move_to_trash(client.account_id, tid)
            .expect("trash");
        server.restart().await;
        client.outbox_empties().await;
        client.sync_ok().await;
        assert_eq!(server.live_count("Archive"), 0);
        assert_eq!(server.live_count("INBOX"), 0);
        assert_eq!(server.live_count("Trash"), 1);
    }

    // 2. No Archive folder yet: offline Done -> Move to Projects moves message to Projects.
    {
        let server = MailServer::start_empty(ServerOptions::default()).await;
        server.add_folder("Projects", None);
        server.deliver("INBOX", mail("a3", "No Archive Done Move"));
        let (_dir, client) = connect(&server).await;
        let tid = client.thread("No Archive Done Move").id;
        let proj = client.folder("Projects").id;
        server.stop();
        client
            .store
            .mark_done_archive(client.account_id, tid)
            .expect("done");
        client
            .store
            .move_thread(client.account_id, tid, proj, None)
            .expect("move");
        server.restart().await;
        client.outbox_empties().await;
        client.sync_ok().await;
        assert_eq!(server.live_count("Archive"), 0);
        assert_eq!(server.live_count("INBOX"), 0);
        assert_eq!(server.live_count("Projects"), 1);
    }

    // 3. No Trash folder yet: Trash -> Untrash auto-creates Trash then restores message to INBOX
    //    while leaving a Sent reply in Sent.
    {
        let server = MailServer::start_empty(ServerOptions::default()).await;
        server.add_folder("Archive", Some("\\Archive"));
        server.add_folder("Sent", Some("\\Sent"));
        server.deliver("INBOX", mail("a2", "No Trash Untrash"));
        server.deliver_with_flags(
            "Sent",
            Mail {
                id: "a2-sent",
                subject: "Re: No Trash Untrash",
                in_reply_to: Some("a2"),
                from: ME,
                ..Mail::default()
            }
            .build(),
            &["\\Seen"],
        );
        let (_dir, client) = connect(&server).await;
        let tid = client.inbox()[0].id;
        server.stop();
        client
            .store
            .move_to_trash(client.account_id, tid)
            .expect("trash");
        client
            .store
            .untrash_thread(client.account_id, tid, true)
            .expect("untrash");
        server.restart().await;
        client.outbox_empties().await;
        client.sync_ok().await;
        assert_eq!(server.live_count("Trash"), 0);
        assert_eq!(server.live_count("INBOX"), 1);
        assert_eq!(server.live_count("Sent"), 1);
    }

    // 4. Permanently refused Move followed by Trash still trashes the live INBOX copy.
    {
        let server = MailServer::start().await;
        server.add_folder("Projects", None);
        server.deliver("INBOX", mail("b1", "Refused Move Then Trash"));
        let (_dir, client) = connect(&server).await;
        let tid = client.thread("Refused Move Then Trash").id;
        let proj = client.folder("Projects").id;
        server.refuse("UID MOVE", 5);
        client
            .store
            .move_thread(client.account_id, tid, proj, None)
            .expect("move");
        client
            .store
            .move_to_trash(client.account_id, tid)
            .expect("trash");
        client.handle.flush_outbox().await.expect("flush");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            if client
                .store
                .list_pending_mail_outbox(client.account_id)
                .expect("pending")
                .is_empty()
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "outbox did not drain after refused Move"
            );
            let _ = client.handle.flush_outbox().await;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        client.sync_ok().await;
        assert_eq!(server.live_count("INBOX"), 0);
        assert_eq!(server.live_count("Projects"), 0);
        assert_eq!(server.live_count("Trash"), 1);
    }

    // 5. Remote device moves INBOX -> Archive while Trash is pending: once sync learns the new
    //    Archive copy, Trash moves the live Archive copy to Trash.
    {
        let server = MailServer::start().await;
        let uid = server.deliver("INBOX", mail("c1", "Remote Move Under Trash"));
        let (_dir, client) = connect(&server).await;
        let tid = client.thread("Remote Move Under Trash").id;
        server.refuse("UID MOVE", 1);
        client
            .store
            .move_to_trash(client.account_id, tid)
            .expect("trash");
        server.move_mail("INBOX", uid, "Archive");
        client.sync_ok().await;
        client.outbox_empties().await;
        client.sync_ok().await;
        assert_eq!(server.live_count("Archive"), 0);
        assert_eq!(server.live_count("INBOX"), 0);
        assert_eq!(server.live_count("Trash"), 1);
    }
}

#[tokio::test]
async fn imap_one_inbox_one_sent_preserves_sent_across_remote_moves_and_lost_reply() {
    use pigeon_connector::coordinator::CoordinatorConfig;
    use support::imap_server::ServerOptions;
    use support::{mail, open_store};

    async fn connect(server: &MailServer) -> (tempfile::TempDir, Client) {
        let (dir, store, account_id) = open_store();
        let client = Client::resume(
            store,
            account_id,
            imap_config(server),
            CoordinatorConfig {
                focused_poll_interval: Duration::from_millis(60),
                ..quiet_config()
            },
        );
        client.sync_ok().await;
        (dir, client)
    }

    fn sent_reply(id: &'static str, subj: &'static str, to: &'static str) -> Vec<u8> {
        Mail {
            id,
            subject: subj,
            in_reply_to: Some(to),
            from: ME,
            ..Mail::default()
        }
        .build()
    }

    // 1. Offline Trash while another device already moved the INBOX copy to Trash.
    {
        let server = MailServer::start().await;
        let uid = server.deliver("INBOX", mail("r8-t1", "Lunch"));
        server.deliver_with_flags(
            "Sent",
            sent_reply("r8-t1-s", "Re: Lunch", "r8-t1"),
            &["\\Seen"],
        );
        let (_dir, client) = connect(&server).await;
        let tid = client.inbox()[0].id;
        assert_eq!(client.detail(tid).messages.len(), 2);
        server.stop();
        client
            .store
            .move_to_trash(client.account_id, tid)
            .expect("offline trash");
        server.move_mail("INBOX", uid, "Trash");
        server.restart().await;
        client.sync_ok().await;
        client.outbox_empties().await;
        client.sync_ok().await;
        assert_eq!(server.live_count("Sent"), 1);
        assert_eq!(server.live_count("Trash"), 1);
        assert_eq!(server.live_count("INBOX"), 0);
    }

    // 2. Trash ran on server, reply was lost (refused after move), retry must not move Sent.
    {
        let server = MailServer::start().await;
        let uid = server.deliver("INBOX", mail("r8-u1", "Dinner"));
        server.deliver_with_flags(
            "Sent",
            sent_reply("r8-u1-s", "Re: Dinner", "r8-u1"),
            &["\\Seen"],
        );
        let (_dir, client) = connect(&server).await;
        let tid = client.inbox()[0].id;
        server.refuse("UID MOVE", 1);
        server.move_mail("INBOX", uid, "Trash");
        client
            .store
            .move_to_trash(client.account_id, tid)
            .expect("trash");
        let _ = client.handle.flush_outbox().await;
        client.sync_ok().await;
        client.outbox_empties().await;
        client.sync_ok().await;
        assert_eq!(server.live_count("Sent"), 1);
        assert_eq!(server.live_count("Trash"), 1);
        assert_eq!(server.live_count("INBOX"), 0);
    }

    // 3. Offline Move to Projects while another device already moved the INBOX copy to Projects.
    {
        let server = MailServer::start().await;
        server.add_folder("Projects", None);
        let uid = server.deliver("INBOX", mail("r8-v1", "Plan"));
        server.deliver_with_flags(
            "Sent",
            sent_reply("r8-v1-s", "Re: Plan", "r8-v1"),
            &["\\Seen"],
        );
        let (_dir, client) = connect(&server).await;
        let tid = client.inbox()[0].id;
        let proj = client.folder("Projects").id;
        server.stop();
        client
            .store
            .move_thread(client.account_id, tid, proj, None)
            .expect("offline move");
        server.move_mail("INBOX", uid, "Projects");
        server.restart().await;
        client.sync_ok().await;
        client.outbox_empties().await;
        client.sync_ok().await;
        assert_eq!(server.live_count("Sent"), 1);
        assert_eq!(server.live_count("Projects"), 1);
        assert_eq!(server.live_count("INBOX"), 0);
    }

    // 4. Offline Trash while another device expunged the INBOX copy for good.
    {
        let server = MailServer::start().await;
        let uid = server.deliver("INBOX", mail("r8-w1", "Gone"));
        server.deliver_with_flags(
            "Sent",
            sent_reply("r8-w1-s", "Re: Gone", "r8-w1"),
            &["\\Seen"],
        );
        let (_dir, client) = connect(&server).await;
        let tid = client.inbox()[0].id;
        server.stop();
        client
            .store
            .move_to_trash(client.account_id, tid)
            .expect("offline trash");
        server.expunge("INBOX", uid);
        server.restart().await;
        client.sync_ok().await;
        client.outbox_empties().await;
        client.sync_ok().await;
        assert_eq!(server.live_count("Sent"), 1);
        assert_eq!(server.live_count("Trash"), 0);
        assert_eq!(server.live_count("INBOX"), 0);
    }

    // 5. No Archive folder yet on 1 Inbox + 1 Sent: offline Done -> Trash moves INBOX to Trash
    //    without pulling Sent into Trash.
    {
        let server = MailServer::start_empty(ServerOptions::default()).await;
        server.add_folder("Sent", Some("\\Sent"));
        server.add_folder("Trash", Some("\\Trash"));
        server.deliver("INBOX", mail("r8-x1", "No Archive Sent"));
        server.deliver_with_flags(
            "Sent",
            sent_reply("r8-x1-s", "Re: No Archive Sent", "r8-x1"),
            &["\\Seen"],
        );
        let (_dir, client) = connect(&server).await;
        let tid = client.inbox()[0].id;
        server.stop();
        client
            .store
            .mark_done_archive(client.account_id, tid)
            .expect("done");
        client
            .store
            .move_to_trash(client.account_id, tid)
            .expect("trash");
        server.restart().await;
        client.outbox_empties().await;
        client.sync_ok().await;
        assert_eq!(server.live_count("Sent"), 1);
        assert_eq!(server.live_count("Trash"), 1);
        assert_eq!(server.live_count("Archive"), 0);
        assert_eq!(server.live_count("INBOX"), 0);
    }
}

#[tokio::test]
async fn imap_separate_syncs_with_reused_message_id_ingest_distinct_threads_while_linking_moves_and_sends()
 {
    use chrono::{DateTime, Duration as ChronoDuration};

    let day_0 = DateTime::from_timestamp(1_790_000_000, 0).expect("day 0");
    let day_30 = day_0 + ChronoDuration::days(30);
    let shared_id = "static-crosscert-template";

    let renewal_notice = Mail {
        id: shared_id,
        subject: "Renewal notice",
        body: "Please renew your certificate.",
        from: "billing@crosscert.example",
        sent_at: day_0,
        ..Mail::default()
    }
    .build();
    let tax_invoice = Mail {
        id: shared_id,
        subject: "Tax invoice",
        body: "Your monthly tax invoice is ready.",
        from: "billing@crosscert.example",
        sent_at: day_30,
        ..Mail::default()
    }
    .build();

    // 1. Mail #1 stays in INBOX; 30 days later Mail #2 arrives in INBOX with the same Message-ID.
    {
        let server = MailServer::start().await;
        server.deliver("INBOX", renewal_notice.clone());
        let client = Client::connect(&server);
        client.sync_ok().await;

        let inbox_first = client.inbox();
        assert_eq!(inbox_first.len(), 1);
        assert_eq!(inbox_first[0].subject, "Renewal notice");
        let renewal_tid = inbox_first[0].id;
        let renewal_mid = client.detail(renewal_tid).messages[0].id;

        server.deliver("INBOX", tax_invoice.clone());
        client.sync_ok().await;

        let inbox_second = client.inbox();
        assert_eq!(
            inbox_second.len(),
            2,
            "second email reusing Message-ID must be ingested as its own thread"
        );
        let invoice_thread = inbox_second
            .iter()
            .find(|t| t.subject == "Tax invoice")
            .expect("Tax invoice visible in INBOX");
        assert_ne!(invoice_thread.id, renewal_tid);
        assert_eq!(invoice_thread.message_count, 1);
        let invoice_mid = client.detail(invoice_thread.id).messages[0].id;
        assert_ne!(invoice_mid, renewal_mid);
        assert_eq!(client.message_count(), 2);

        client.quit().await;
    }

    // 2. Mail #1 moves from INBOX to Archive (must link without duplicating), then Mail #2 arrives
    //    in INBOX with the exact same Message-ID on a later sync.
    {
        let server = MailServer::start().await;
        let uid_1 = server.deliver("INBOX", renewal_notice);
        let client = Client::connect(&server);
        client.sync_ok().await;

        let renewal_tid = client.thread("Renewal notice").id;
        let renewal_mid = client.detail(renewal_tid).messages[0].id;

        server.move_mail("INBOX", uid_1, "Archive");
        client.sync_ok().await;

        assert!(client.inbox().is_empty());
        let archived = client.done();
        assert_eq!(archived.len(), 1);
        assert_eq!(archived[0].id, renewal_tid);
        assert_eq!(
            client.detail(renewal_tid).messages[0].id,
            renewal_mid,
            "moving the same email to Archive must link the existing message row"
        );
        assert_eq!(client.message_count(), 1);

        server.deliver("INBOX", tax_invoice);
        client.sync_ok().await;

        let inbox_after = client.inbox();
        assert_eq!(
            inbox_after.len(),
            1,
            "Tax invoice must appear in INBOX even after Renewal notice moved to Archive"
        );
        assert_eq!(inbox_after[0].subject, "Tax invoice");
        assert_ne!(inbox_after[0].id, renewal_tid);
        assert_eq!(client.done().len(), 1);
        assert_eq!(client.message_count(), 2);

        // 3. Optimistic send echoed back on IMAP Sent without APPENDUID adopts the local row via
        //    identity lookup without creating a duplicate Sent message.
        client.quit().await;
    }

    {
        let server = MailServer::start_with(ServerOptions {
            has_uidplus: false,
            ..ServerOptions::default()
        })
        .await;
        let client = Client::connect(&server);
        client.sync_ok().await;

        client.queue_send("opt-echo-no-uidplus", "Optimistic Echo");
        let opt_mid = client
            .detail(client.in_folder(FolderScope::Role(SystemRole::Sent))[0].id)
            .messages[0]
            .id;
        client.flush().await;
        client.sync_ok().await;

        let sent = client.in_folder(FolderScope::Role(SystemRole::Sent));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].subject, "Optimistic Echo");
        assert_eq!(sent[0].message_count, 1);
        assert_eq!(
            client.detail(sent[0].id).messages[0].id,
            opt_mid,
            "Sent echo without APPENDUID must adopt the optimistic send row cleanly"
        );
        assert_eq!(client.message_count(), 1);

        client.quit().await;
    }
}

#[tokio::test]
async fn imap_local_not_spam_and_remote_junk_to_inbox_rejoin_conversation_live() {
    // 1. Pigeon local "Not Spam" rejoins parent immediately and drains cleanly over IMAP.
    {
        let server = MailServer::start().await;
        server.deliver("INBOX", mail("ns-root-1", "Quarterly Budget"));
        server.deliver(
            "Junk",
            Mail {
                id: "ns-reply-1",
                subject: "Re: Quarterly Budget",
                body: "False-positive spam reply",
                in_reply_to: Some("ns-root-1"),
                ..Mail::default()
            }
            .build(),
        );
        let client = Client::connect(&server);
        client.sync_ok().await;

        let inbox_before = client.inbox();
        assert_eq!(inbox_before.len(), 1);
        assert_eq!(inbox_before[0].message_count, 1);
        let parent_tid = inbox_before[0].id;

        let spam_before = client.in_folder(FolderScope::Role(SystemRole::Spam));
        assert_eq!(spam_before.len(), 1);
        let spam_tid = spam_before[0].id;
        assert_ne!(spam_tid, parent_tid);

        client
            .store
            .set_thread_spam(client.account_id, spam_tid, false)
            .expect("local Not Spam");

        let inbox_immediate = client.inbox();
        assert_eq!(
            inbox_immediate.len(),
            1,
            "local Not Spam must immediately rejoin the reply into its parent thread"
        );
        assert_eq!(inbox_immediate[0].message_count, 2);
        assert!(
            client
                .in_folder(FolderScope::Role(SystemRole::Spam))
                .is_empty()
        );

        client.flush().await;
        client.sync_ok().await;

        let inbox_after = client.inbox();
        assert_eq!(inbox_after.len(), 1);
        assert_eq!(inbox_after[0].message_count, 2);
        assert_eq!(server.live_count("Junk"), 0);
        assert_eq!(server.live_count("INBOX"), 2);

        client.quit().await;
    }

    // 2. Remote IMAP move Junk -> INBOX rejoins parent on live sync without restart.
    {
        let server = MailServer::start().await;
        server.deliver("INBOX", mail("ns-root-2", "Hiring Loop"));
        let junk_uid = server.deliver(
            "Junk",
            Mail {
                id: "ns-reply-2",
                subject: "Re: Hiring Loop",
                body: "Moved out of Junk remotely",
                in_reply_to: Some("ns-root-2"),
                ..Mail::default()
            }
            .build(),
        );
        let client = Client::connect(&server);
        client.sync_ok().await;

        assert_eq!(client.inbox().len(), 1);
        assert_eq!(client.inbox()[0].message_count, 1);
        assert_eq!(
            client.in_folder(FolderScope::Role(SystemRole::Spam)).len(),
            1
        );

        server.move_mail("Junk", junk_uid, "INBOX");
        client.sync_ok().await;

        let inbox_after = client.inbox();
        assert_eq!(
            inbox_after.len(),
            1,
            "remote IMAP Junk -> INBOX must rejoin reply into parent thread on live sync"
        );
        assert_eq!(inbox_after[0].message_count, 2);
        assert!(
            client
                .in_folder(FolderScope::Role(SystemRole::Spam))
                .is_empty()
        );

        client.quit().await;
    }
}

#[tokio::test]
async fn imap_not_spam_undo_preserves_inbox_sibling_across_timestamp_orders_and_delivery_states() {
    let at = |secs: i64| chrono::DateTime::from_timestamp(1_790_000_000 + secs, 0).expect("ts");

    for spam_is_older in [false, true] {
        for wait_for_send in [false, true] {
            let server = MailServer::start().await;
            let (inbox_subj, spam_subj) = if spam_is_older {
                server.deliver(
                    "Junk",
                    Mail {
                        id: "undo-root",
                        subject: "Plan",
                        body: "Older spam root",
                        sent_at: at(0),
                        ..Mail::default()
                    }
                    .build(),
                );
                server.deliver(
                    "INBOX",
                    Mail {
                        id: "undo-reply",
                        subject: "Re: Plan",
                        body: "Newer inbox reply",
                        in_reply_to: Some("undo-root"),
                        sent_at: at(100),
                        ..Mail::default()
                    }
                    .build(),
                );
                ("Re: Plan", "Plan")
            } else {
                server.deliver(
                    "INBOX",
                    Mail {
                        id: "undo-root",
                        subject: "Plan",
                        body: "Older inbox root",
                        sent_at: at(0),
                        ..Mail::default()
                    }
                    .build(),
                );
                server.deliver(
                    "Junk",
                    Mail {
                        id: "undo-reply",
                        subject: "Re: Plan",
                        body: "Newer spam reply",
                        in_reply_to: Some("undo-root"),
                        sent_at: at(100),
                        ..Mail::default()
                    }
                    .build(),
                );
                ("Plan", "Re: Plan")
            };

            let client = Client::connect(&server);
            client.sync_ok().await;

            let inbox_col = client.folder("INBOX").id;
            let junk_col = client.folder("Junk").id;
            let spam_before = client.in_folder(FolderScope::Role(SystemRole::Spam));
            assert_eq!(spam_before.len(), 1);
            let spam_tid = spam_before[0].id;

            if !wait_for_send {
                server.stop();
            }

            let outcome = client
                .store
                .set_thread_spam(client.account_id, spam_tid, false)
                .expect("not spam");
            assert_eq!(outcome.affected_message_ids.len(), 1);

            if wait_for_send {
                client.flush().await;
                assert_eq!(server.live_count("INBOX"), 2);
                assert_eq!(server.live_count("Junk"), 0);

                assert!(
                    !client
                        .store
                        .cancel_waiting_mutation(outcome.mutation_id)
                        .expect("cancel already-sent op")
                );
                client
                    .store
                    .move_messages(
                        client.account_id,
                        outcome.affected_message_ids,
                        junk_col,
                        Some(inbox_col),
                    )
                    .expect("post-send undo move_messages");
            } else {
                let _ = client.handle.flush_outbox().await;
                eventually("outbox pause while offline", || {
                    client
                        .store
                        .outbox_pause(client.account_id)
                        .ok()
                        .flatten()
                        .map(|_| ())
                })
                .await;
                assert!(
                    client
                        .store
                        .cancel_waiting_mutation(outcome.mutation_id)
                        .expect("cancel waiting offline not-spam")
                );
                server.restart().await;
            }

            client.flush().await;
            client.sync_ok().await;

            assert_eq!(
                (server.live_count("INBOX"), server.live_count("Junk")),
                (1, 1),
                "server folders must hold 1 INBOX and 1 Junk message (spam_is_older={spam_is_older}, sent={wait_for_send})"
            );
            let inbox_after = client.inbox();
            let spam_after = client.in_folder(FolderScope::Role(SystemRole::Spam));
            assert_eq!(inbox_after.len(), 1);
            assert_eq!(inbox_after[0].message_count, 1);
            assert_eq!(inbox_after[0].subject, inbox_subj);
            assert_eq!(spam_after.len(), 1);
            assert_eq!(spam_after[0].message_count, 1);
            assert_eq!(spam_after[0].subject, spam_subj);
            assert_ne!(inbox_after[0].id, spam_after[0].id);

            client.quit().await;
        }
    }
}

#[tokio::test]
async fn imap_refused_earlier_move_before_mark_as_spam_preserves_spam_target_and_sent_reply() {
    use support::mail;

    let server = MailServer::start().await;
    server.add_folder("Projects", None);
    server.deliver("INBOX", mail("spam-race-root", "Vendor Pitch"));
    server.deliver_with_flags(
        "Sent",
        Mail {
            id: "spam-race-reply",
            subject: "Re: Vendor Pitch",
            in_reply_to: Some("spam-race-root"),
            from: ME,
            ..Mail::default()
        }
        .build(),
        &["\\Seen"],
    );

    let client = Client::connect(&server);
    client.sync_ok().await;

    let tid = client.inbox()[0].id;
    assert_eq!(client.detail(tid).messages.len(), 2);
    let projects_col = client.folder("Projects").id;

    server.refuse("UID MOVE", 5);
    client
        .store
        .move_thread(client.account_id, tid, projects_col, None)
        .expect("queue earlier move");
    client
        .store
        .set_thread_spam(client.account_id, tid, true)
        .expect("queue subsequent mark as spam");

    client.handle.flush_outbox().await.expect("flush");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if client
            .store
            .list_pending_mail_outbox(client.account_id)
            .expect("pending")
            .is_empty()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "outbox did not drain after refused move before mark as spam"
        );
        let _ = client.handle.flush_outbox().await;
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    client.sync_ok().await;

    assert_eq!(server.live_count("INBOX"), 0);
    assert_eq!(server.live_count("Projects"), 0);
    assert_eq!(server.live_count("Junk"), 1);
    assert_eq!(server.live_count("Sent"), 1);

    assert!(client.inbox().is_empty());
    let spam_after = client.in_folder(FolderScope::Role(SystemRole::Spam));
    assert_eq!(spam_after.len(), 1);
    let sent_after = client.in_folder(FolderScope::Role(SystemRole::Sent));
    assert_eq!(sent_after.len(), 1);

    client.quit().await;
}

#[tokio::test]
async fn imap_refused_not_spam_before_move_reisolates_spam_and_moves_inbox_parent() {
    use support::mail;

    let server = MailServer::start().await;
    server.add_folder("Projects", None);
    server.deliver("INBOX", mail("not-spam-move-root", "Vendor Contract"));
    server.deliver(
        "Junk",
        Mail {
            id: "not-spam-move-reply",
            subject: "Re: Vendor Contract",
            in_reply_to: Some("not-spam-move-root"),
            ..Mail::default()
        }
        .build(),
    );

    let client = Client::connect(&server);
    client.sync_ok().await;

    let inbox_before = client.inbox();
    assert_eq!(inbox_before.len(), 1);
    let inbox_tid = inbox_before[0].id;
    let spam_before = client.in_folder(FolderScope::Role(SystemRole::Spam));
    assert_eq!(spam_before.len(), 1);
    let spam_tid = spam_before[0].id;
    assert_ne!(inbox_tid, spam_tid);
    let projects_col = client.folder("Projects").id;

    server.refuse("UID MOVE", 5);
    client
        .store
        .set_thread_spam(client.account_id, spam_tid, false)
        .expect("queue not spam");
    let merged_inbox = client.inbox();
    assert_eq!(merged_inbox.len(), 1);
    let merged_tid = merged_inbox[0].id;
    assert_eq!(client.detail(merged_tid).messages.len(), 2);
    client
        .store
        .move_thread(client.account_id, merged_tid, projects_col, None)
        .expect("queue move to projects");

    client.handle.flush_outbox().await.expect("flush");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if client
            .store
            .list_pending_mail_outbox(client.account_id)
            .expect("pending")
            .is_empty()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "outbox did not drain after refused not spam before move"
        );
        let _ = client.handle.flush_outbox().await;
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    client.sync_ok().await;

    assert_eq!(server.live_count("INBOX"), 0);
    assert_eq!(server.live_count("Junk"), 1);
    assert_eq!(server.live_count("Projects"), 1);

    assert!(client.inbox().is_empty());
    let spam_after = client.in_folder(FolderScope::Role(SystemRole::Spam));
    assert_eq!(spam_after.len(), 1);
    assert_eq!(spam_after[0].message_count, 1);
    let projects_after = client.in_folder(FolderScope::Collection(projects_col));
    assert_eq!(projects_after.len(), 1);
    assert_eq!(projects_after[0].message_count, 1);
    assert_ne!(spam_after[0].id, projects_after[0].id);
    assert_eq!(client.detail(spam_after[0].id).messages.len(), 1);
    assert_eq!(client.detail(projects_after[0].id).messages.len(), 1);

    client.quit().await;
}

#[tokio::test]
async fn imap_bodystructure_classifies_gmail_cid_attachments_vs_referenced_inline_logos() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use pigeon_connector::coordinator::{AccountCoordinator, CoordinatorConnection};
    use pigeon_connector::imap_smtp::{ImapAuth, ImapSmtpConfig, ImapSmtpConnector, ImapTlsMode};
    use pigeon_connector::store_adapter::PimStoreMailAdapter;
    use pigeon_core::model::{
        Account, AccountId, AccountSettings, CalendarCapabilities, InboxFilterMode,
        ProviderCapabilities, ProviderKind, SyncCursor,
    };
    use pigeon_store::{MemoryCredentialVault, PimStore, StoreConfig, ThreadListQuery};
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use zeroize::Zeroizing;

    let (ca_der, acceptor) = support::imap_server::loopback_tls();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind imap");
    let addr = listener.local_addr().expect("addr");

    let encoded_xltx = BASE64_STANDARD.encode("팁스 과제 구입품 라벨_A4 6칸.xltx".as_bytes());
    let header_raw = format!(
        concat!(
            "From: Group Sender <sender@example.com>\r\n",
            "To: Me <me@example.com>\r\n",
            "Subject: [Archive/Files] =?UTF-8?B?{name}?=\r\n",
            "Date: Tue, 29 Dec 2026 09:00:00 +0000\r\n",
            "Message-ID: <imap-gmail-cid@example.com>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"mix1\"\r\n",
            "\r\n",
        ),
        name = encoded_xltx,
    )
    .into_bytes();
    let html_body = b"<p>Attached template</p><img src=\"cid:logo123\">".to_vec();
    let bs = format!(
        concat!(
            "(",
            "(\"TEXT\" \"HTML\" (\"CHARSET\" \"UTF-8\") NIL NIL \"8BIT\" {html_len} 1 NIL NIL NIL NIL)",
            "(\"APPLICATION\" \"VND.OPENXMLFORMATS-OFFICEDOCUMENT.SPREADSHEETML.TEMPLATE\" (\"NAME\" \"=?UTF-8?B?{name}?=\") \"<f_my6zbqbu0>\" NIL \"BASE64\" 14320 NIL (\"ATTACHMENT\" (\"FILENAME\" \"=?UTF-8?B?{name}?=\")) NIL NIL)",
            "(\"APPLICATION\" \"PDF\" (\"NAME\" \"contract.pdf\") \"<apple-pdf>\" NIL \"BASE64\" 4096 NIL (\"INLINE\" (\"FILENAME\" \"contract.pdf\")) NIL NIL)",
            "(\"IMAGE\" \"PNG\" (\"NAME\" \"logo.png\") \"<logo123>\" NIL \"BASE64\" 512 NIL (\"INLINE\" (\"FILENAME\" \"logo.png\")) NIL NIL)",
            "(\"IMAGE\" \"JPEG\" (\"NAME\" \"photo.jpg\") \"<f_photo1>\" NIL \"BASE64\" 8192 NIL (\"INLINE\" (\"FILENAME\" \"photo.jpg\")) NIL NIL)",
            " \"MIXED\" (\"BOUNDARY\" \"mix1\") NIL NIL NIL)"
        ),
        html_len = html_body.len(),
        name = encoded_xltx,
    );

    let server_task = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let header_raw = header_raw.clone();
            let html_body = html_body.clone();
            let bs = bs.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(socket).await else {
                    return;
                };
                let (read_half, mut write_half) = tokio::io::split(tls);
                let mut reader = BufReader::new(read_half);
                let _ = write_half
                    .write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] ready\r\n")
                    .await;
                let _ = write_half.flush().await;
                let mut line = String::new();
                loop {
                    line.clear();
                    if matches!(reader.read_line(&mut line).await, Ok(0) | Err(_)) {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    let mut parts = trimmed.splitn(3, ' ');
                    let tag = parts.next().unwrap_or("A0");
                    let cmd = parts.next().unwrap_or("").to_ascii_uppercase();
                    let rest = parts.next().unwrap_or("");
                    match cmd.as_str() {
                        "CAPABILITY" => {
                            let _ = write_half
                                .write_all(
                                    format!(
                                        "* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK CAPABILITY\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        }
                        "LOGIN" => {
                            let _ = write_half
                                .write_all(format!("{tag} OK LOGIN\r\n").as_bytes())
                                .await;
                        }
                        "LIST" => {
                            let _ = write_half
                                .write_all(
                                    format!(
                                        "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK LIST\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        }
                        "SELECT" => {
                            let _ = write_half
                                .write_all(
                                    format!(
                                        "* 1 EXISTS\r\n* OK [UIDVALIDITY 11] ok\r\n* OK [UIDNEXT 2] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        }
                        "UID" => {
                            let rest_upper = rest.to_ascii_uppercase();
                            if rest_upper.starts_with("SEARCH") {
                                let _ = write_half
                                    .write_all(
                                        format!("* SEARCH 1\r\n{tag} OK SEARCH\r\n").as_bytes(),
                                    )
                                    .await;
                            } else if rest_upper.contains("BODYSTRUCTURE") {
                                let prefix = format!(
                                    "* 1 FETCH (UID 1 FLAGS () INTERNALDATE \"29-Dec-2026 09:00:00 +0000\" RFC822.SIZE 32000 BODYSTRUCTURE {bs} BODY[HEADER] {{{}}}\r\n",
                                    header_raw.len()
                                );
                                let _ = write_half.write_all(prefix.as_bytes()).await;
                                let _ = write_half.write_all(&header_raw).await;
                                let _ = write_half
                                    .write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes())
                                    .await;
                            } else if rest_upper.contains("BODY.PEEK[1]") {
                                let prefix = format!(
                                    "* 1 FETCH (UID 1 FLAGS () INTERNALDATE \"29-Dec-2026 09:00:00 +0000\" BODY[1] {{{}}}\r\n",
                                    html_body.len()
                                );
                                let _ = write_half.write_all(prefix.as_bytes()).await;
                                let _ = write_half.write_all(&html_body).await;
                                let _ = write_half
                                    .write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes())
                                    .await;
                            } else {
                                let _ = write_half
                                    .write_all(
                                        format!("{tag} NO unexpected FETCH {rest}\r\n").as_bytes(),
                                    )
                                    .await;
                            }
                        }
                        "LOGOUT" => {
                            let _ = write_half
                                .write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes())
                                .await;
                            break;
                        }
                        _ => {
                            let _ = write_half
                                .write_all(format!("{tag} OK done\r\n").as_bytes())
                                .await;
                        }
                    }
                    let _ = write_half.flush().await;
                }
            });
        }
    });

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
            primary_email: "me@example.com".to_string(),
            display_name: "Me".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: chrono::Utc::now(),
        })
        .expect("account");

    let mut cfg = ImapSmtpConfig::standard("me@example.com", "127.0.0.1", "127.0.0.1");
    cfg.imap_port = addr.port();
    cfg.imap_tls = ImapTlsMode::ImplicitTls;
    cfg.server_name_override = Some("localhost".to_string());
    cfg.custom_ca_der = Some(ca_der);
    let driver = ImapSmtpConnector::new(
        cfg,
        ImapAuth::Login {
            username: "me@example.com".to_string(),
            password: Zeroizing::new("secret".to_string()),
        },
    );
    let (dirty_tx, _dirty_rx) = async_channel::bounded(64);
    let (handle, join) = AccountCoordinator::spawn_connection(
        account_id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        quiet_config(),
    );

    handle.sync_now().await.expect("sync now");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let thread = loop {
        let page = store
            .list_threads(&ThreadListQuery {
                account_id: Some(account_id),
                filter_mode: InboxFilterMode::ActiveOnly,
                limit: 10,
                cursor: None,
            })
            .expect("list threads");
        if let Some(first) = page.items.into_iter().next() {
            break first;
        }
        assert!(tokio::time::Instant::now() < deadline, "sync timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    assert!(thread.has_attachments);
    let detail = store
        .get_thread_detail(thread.id)
        .expect("detail")
        .expect("exists");
    let xltx = detail
        .attachments
        .iter()
        .find(|a| a.filename == "팁스 과제 구입품 라벨_A4 6칸.xltx")
        .expect("xltx");
    assert!(!xltx.is_inline);

    let pdf = detail
        .attachments
        .iter()
        .find(|a| a.filename == "contract.pdf")
        .expect("pdf");
    assert!(!pdf.is_inline);

    let logo = detail
        .attachments
        .iter()
        .find(|a| a.filename == "logo.png")
        .expect("logo");
    assert!(logo.is_inline);

    let photo = detail
        .attachments
        .iter()
        .find(|a| a.filename == "photo.jpg")
        .expect("photo");
    assert!(!photo.is_inline);

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
    server_task.abort();
}

#[tokio::test]
async fn deep_nested_bodystructure_recovers_via_header_and_raw_mime_fallback() {
    use pigeon_connector::coordinator::{AccountCoordinator, CoordinatorConnection};
    use pigeon_connector::imap_smtp::{ImapAuth, ImapSmtpConfig, ImapSmtpConnector, ImapTlsMode};
    use pigeon_connector::store_adapter::PimStoreMailAdapter;
    use pigeon_core::model::{
        Account, AccountId, AccountSettings, CalendarCapabilities, InboxFilterMode,
        ProviderCapabilities, ProviderKind, SyncCursor,
    };
    use pigeon_store::{MemoryCredentialVault, PimStore, StoreConfig, ThreadListQuery};
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use zeroize::Zeroizing;

    let (ca_der, acceptor) = support::imap_server::loopback_tls();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind imap");
    let addr = listener.local_addr().expect("addr");

    let header_raw = concat!(
        "From: Deep Nesting <deep@example.com>\r\n",
        "To: Me <me@example.com>\r\n",
        "Subject: Deeply Nested Multipart\r\n",
        "Date: Tue, 29 Dec 2026 10:00:00 +0000\r\n",
        "Message-ID: <deep-nested-12@example.com>\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: text/plain; charset=UTF-8\r\n",
        "\r\n",
    )
    .as_bytes()
    .to_vec();
    let full_raw = [header_raw.as_slice(), b"Recovered body text\r\n"].concat();

    // 12 nested multipart layers exceed imap-codec's 8-level BODYSTRUCTURE recursion cap.
    let mut deep_bs =
        "(\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 21 1 NIL NIL NIL NIL)"
            .to_string();
    for _ in 0..12 {
        deep_bs = format!("({deep_bs} \"MIXED\")");
    }

    let server_task = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let header_raw = header_raw.clone();
            let full_raw = full_raw.clone();
            let deep_bs = deep_bs.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(socket).await else {
                    return;
                };
                let (read_half, mut write_half) = tokio::io::split(tls);
                let mut reader = BufReader::new(read_half);
                let _ = write_half
                    .write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] ready\r\n")
                    .await;
                let _ = write_half.flush().await;
                let mut line = String::new();
                loop {
                    line.clear();
                    if matches!(reader.read_line(&mut line).await, Ok(0) | Err(_)) {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    let mut parts = trimmed.splitn(3, ' ');
                    let tag = parts.next().unwrap_or("A0");
                    let cmd = parts.next().unwrap_or("").to_ascii_uppercase();
                    let rest = parts.next().unwrap_or("");
                    match cmd.as_str() {
                        "CAPABILITY" => {
                            let _ = write_half
                                .write_all(
                                    format!(
                                        "* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK CAPABILITY\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        }
                        "LOGIN" => {
                            let _ = write_half
                                .write_all(format!("{tag} OK LOGIN\r\n").as_bytes())
                                .await;
                        }
                        "LIST" => {
                            let _ = write_half
                                .write_all(
                                    format!(
                                        "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK LIST\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        }
                        "SELECT" => {
                            let _ = write_half
                                .write_all(
                                    format!(
                                        "* 1 EXISTS\r\n* OK [UIDVALIDITY 11] ok\r\n* OK [UIDNEXT 2] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        }
                        "UID" => {
                            let rest_upper = rest.to_ascii_uppercase();
                            if rest_upper.starts_with("SEARCH") {
                                let _ = write_half
                                    .write_all(
                                        format!("* SEARCH 1\r\n{tag} OK SEARCH\r\n").as_bytes(),
                                    )
                                    .await;
                            } else if rest_upper.contains("BODYSTRUCTURE") {
                                let prefix = format!(
                                    "* 1 FETCH (UID 1 FLAGS () INTERNALDATE \"29-Dec-2026 10:00:00 +0000\" RFC822.SIZE {} BODYSTRUCTURE {deep_bs} BODY[HEADER] {{{}}}\r\n",
                                    full_raw.len(),
                                    header_raw.len()
                                );
                                let _ = write_half.write_all(prefix.as_bytes()).await;
                                let _ = write_half.write_all(&header_raw).await;
                                let _ = write_half
                                    .write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes())
                                    .await;
                            } else if rest_upper.contains("BODY.PEEK[HEADER]") {
                                let prefix = format!(
                                    "* 1 FETCH (UID 1 FLAGS () INTERNALDATE \"29-Dec-2026 10:00:00 +0000\" RFC822.SIZE {} BODY[HEADER] {{{}}}\r\n",
                                    full_raw.len(),
                                    header_raw.len()
                                );
                                let _ = write_half.write_all(prefix.as_bytes()).await;
                                let _ = write_half.write_all(&header_raw).await;
                                let _ = write_half
                                    .write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes())
                                    .await;
                            } else if rest_upper.contains("BODY.PEEK[]") {
                                let prefix = format!(
                                    "* 1 FETCH (UID 1 FLAGS () INTERNALDATE \"29-Dec-2026 10:00:00 +0000\" BODY[] {{{}}}\r\n",
                                    full_raw.len()
                                );
                                let _ = write_half.write_all(prefix.as_bytes()).await;
                                let _ = write_half.write_all(&full_raw).await;
                                let _ = write_half
                                    .write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes())
                                    .await;
                            } else {
                                let _ = write_half
                                    .write_all(format!("{tag} NO unexpected {rest}\r\n").as_bytes())
                                    .await;
                            }
                        }
                        "LOGOUT" => {
                            let _ = write_half
                                .write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes())
                                .await;
                            break;
                        }
                        _ => {
                            let _ = write_half
                                .write_all(format!("{tag} OK done\r\n").as_bytes())
                                .await;
                        }
                    }
                    let _ = write_half.flush().await;
                }
            });
        }
    });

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
            primary_email: "me@example.com".to_string(),
            display_name: "Me".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: chrono::Utc::now(),
        })
        .expect("account");

    let mut cfg = ImapSmtpConfig::standard("me@example.com", "127.0.0.1", "127.0.0.1");
    cfg.imap_port = addr.port();
    cfg.imap_tls = ImapTlsMode::ImplicitTls;
    cfg.server_name_override = Some("localhost".to_string());
    cfg.custom_ca_der = Some(ca_der);
    let driver = ImapSmtpConnector::new(
        cfg,
        ImapAuth::Login {
            username: "me@example.com".to_string(),
            password: Zeroizing::new("secret".to_string()),
        },
    );
    let (dirty_tx, _dirty_rx) = async_channel::bounded(64);
    let (handle, join) = AccountCoordinator::spawn_connection(
        account_id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        quiet_config(),
    );

    handle.sync_now().await.expect("sync now");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let thread = loop {
        let page = store
            .list_threads(&ThreadListQuery {
                account_id: Some(account_id),
                filter_mode: InboxFilterMode::ActiveOnly,
                limit: 10,
                cursor: None,
            })
            .expect("list threads");
        if let Some(first) = page.items.into_iter().next() {
            break first;
        }
        assert!(tokio::time::Instant::now() < deadline, "sync timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    assert_eq!(thread.subject, "Deeply Nested Multipart");
    assert!(thread.snippet.contains("Recovered body text"));

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
    server_task.abort();
}

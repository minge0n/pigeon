#[path = "../../pigeon-connector/tests/support/mod.rs"]
mod servers;
mod support;

use std::sync::Arc;
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use gpui::{Modifiers, TestAppContext, VisualTestContext};
use pigeon_connector::coordinator::CoordinatorConfig;
use pigeon_core::model::{
    Account, AccountId, AccountSettings, CalendarCapabilities, EmailAddress, ProviderCapabilities,
    ProviderKind, SyncCursor,
};
use pigeon_store::{MemoryCredentialVault, PimStore, SendHoldRequest, StoreConfig};
use pigeon_ui::{MailUiBackend, SqliteMailUiBackend, ThreadListQuery, TokioRuntime};
use servers::imap_server::MailServer;
use servers::{ME, auth, imap_config, mail, quiet_config};
use support::{open_workspace, wait_until};
use tempfile::TempDir;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_send_is_requeued_on_startup_and_counted() {
    let tmp = TempDir::new().expect("tempdir");
    let vault = Arc::new(MemoryCredentialVault::new());
    let store = PimStore::open(
        StoreConfig::new(tmp.path().join("pim.sqlite3"), tmp.path().join("blobs")),
        vault,
    )
    .expect("open PimStore");

    let account_id = AccountId::new_v7();
    store
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: "min@acme.dev".to_string(),
            display_name: "Min".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        })
        .expect("upsert account");

    // Verify crash-interrupted in_flight SendMessage is re-queued on startup recovery
    let now = Utc::now();
    let send_outcome = store
        .enqueue_send_with_hold(SendHoldRequest {
            account_id,
            thread_id: None,
            from: EmailAddress::new(Some("Min"), "min@acme.dev"),
            to: vec![EmailAddress::new(Some("Bob"), "bob@acme.dev")],
            subject: "Crash Recovery Send".to_string(),
            snippet: "Hello".to_string(),
            rfc_message_id: "<crash-send-1@acme.dev>".to_string(),
            raw_eml_relpath: "eml/crash.eml.zst".to_string(),
            associated_remote_draft_id: None,
            hold_duration_secs: 0,
            now,
        })
        .expect("enqueue immediate send");
    let claimed = store
        .claim_next_mail_mutation(account_id, now)
        .expect("claim")
        .expect("claimed send");
    assert_eq!(claimed.id, send_outcome.mutation_id);

    let recovery = store
        .recover_outbox_on_startup(now + ChronoDuration::seconds(5))
        .expect("startup recovery");
    assert_eq!(recovery.interrupted_in_flight_sends.len(), 1);
    assert_eq!(store.count_unsent_messages().expect("count"), 1);
    let requeued = store
        .claim_next_mail_mutation(account_id, now + ChronoDuration::seconds(6))
        .expect("re-claim after recovery")
        .expect("interrupted in_flight SendMessage must be re-queued on startup");
    assert_eq!(requeued.id, send_outcome.mutation_id);

    // Verify lightweight SQL folder counts match backend counts
    let backend = SqliteMailUiBackend::new(store.clone(), tokio::runtime::Handle::current());
    let counts = backend.folder_counts();
    assert_eq!(counts.done_archived, 0, "sent mail is not Done (REQ-018)");
    assert_eq!(counts.trash, 0);
}

/// Lets the window ask about the outbox `count` more times.
fn check_outbox(count: usize, cx: &mut VisualTestContext) {
    for _ in 0..count {
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
    }
}

#[gpui::test]
fn changes_that_wait_for_a_server_are_explained_until_they_are_sent(cx: &mut TestAppContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    cx.executor().allow_parking();
    let handle = cx.update(|cx| cx.global::<TokioRuntime>().handle());
    let server = handle.block_on(MailServer::start());
    for id in ["one", "two"] {
        server.deliver("INBOX", mail(id, id));
    }
    let (_dir, store, account_id) = servers::open_store();
    let backend = Arc::new(SqliteMailUiBackend::new(store.clone(), handle.clone()));
    let config = CoordinatorConfig {
        base_backoff: Duration::from_secs(600),
        max_backoff: Duration::from_secs(600),
        ..quiet_config()
    };
    backend
        .spawn_imap_caldav_coordinator(account_id, imap_config(&server), auth(), None, config)
        .expect("start the account");
    backend.trigger_sync(None).expect("sync");
    let inbox = || backend.list_threads(&ThreadListQuery::default());
    wait_until(cx, "the inbox", || inbox().len() == 2);
    let (workspace, cx) = open_workspace(backend.clone(), cx);
    let is_sent = || {
        let pending = store.list_pending_mail_outbox(account_id).expect("outbox");
        pending.is_empty()
    };

    backend
        .set_thread_done(inbox()[0].id, true)
        .expect("mark done");
    for _ in 0..3 {
        check_outbox(1, cx);
        assert!(cx.debug_bounds("outbox-paused").is_none());
    }
    wait_until(cx, "an ordinary change", is_sent);

    server.stop();
    backend
        .set_thread_done(inbox()[0].id, true)
        .expect("mark done offline");
    wait_until(cx, "the outage", || {
        backend.outbox_pause(account_id).is_some()
    });
    check_outbox(2, cx);
    let strip = cx.debug_bounds("outbox-paused").expect("the notice");
    workspace.read_with(cx, |ws, _| {
        let [paused] = ws.paused_outboxes() else {
            panic!("one account is paused: {:?}", ws.paused_outboxes());
        };
        assert_eq!(paused.email, ME);
        assert!(!paused.reason.trim().is_empty());
        let wait = paused.retry_at.expect("a next attempt") - Utc::now();
        assert!((500..=750).contains(&wait.num_seconds()), "{wait}");
    });

    handle.block_on(server.restart());
    let try_now = gpui::point(strip.right() - gpui::px(45.0), strip.top() + gpui::px(20.0));
    cx.simulate_click(try_now, Modifiers::none());
    wait_until(cx, "the change to be sent", is_sent);
    check_outbox(2, cx);
    assert!(cx.debug_bounds("outbox-paused").is_none());
    assert_eq!(server.count("INBOX"), 0);
}

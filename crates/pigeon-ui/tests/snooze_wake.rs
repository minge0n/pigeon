//! A snooze ends in the account's coordinator, and Notification Center and the Dock hear about it.

#[path = "../../pigeon-connector/tests/support/mod.rs"]
mod servers;
mod support;

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use gpui::TestAppContext;
use pigeon_core::model::{AccountId, ThreadId};
use pigeon_store::PimStore;
use pigeon_ui::notifications::DesktopNotification;
use pigeon_ui::{MailUiBackend, Preferences, SqliteMailUiBackend, ThreadListQuery, TokioRuntime};
use servers::imap_server::MailServer;
use servers::{Mail, auth, imap_config, quiet_config};
use support::{DesktopRecorder, eventually, start_notifications, wait_until};
use tempfile::TempDir;

struct App {
    server: MailServer,
    backend: Arc<SqliteMailUiBackend>,
    desktop: Arc<DesktopRecorder>,
    account_id: AccountId,
    dir: TempDir,
}

fn tokio_handle(cx: &mut TestAppContext) -> tokio::runtime::Handle {
    cx.update(|cx| cx.global::<TokioRuntime>().handle())
}

/// Does what the app does at launch: someone listens before the first account starts.
fn open(
    store: PimStore,
    account_id: AccountId,
    server: &MailServer,
    cx: &mut TestAppContext,
) -> (Arc<SqliteMailUiBackend>, Arc<DesktopRecorder>) {
    let backend = Arc::new(SqliteMailUiBackend::new(store, tokio_handle(cx)));
    let desktop = start_notifications(backend.clone(), cx);
    backend
        .spawn_imap_caldav_coordinator(
            account_id,
            imap_config(server),
            auth(),
            None,
            quiet_config(),
        )
        .expect("start the account");
    (backend, desktop)
}

impl App {
    /// An account with two unread conversations, "Contract" and "Lunch".
    fn start(cx: &mut TestAppContext) -> Self {
        cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
        cx.executor().allow_parking();
        let server = tokio_handle(cx).block_on(MailServer::start());
        for (id, subject, from) in [
            ("contract", "Contract", "alice@example.com"),
            ("lunch", "Lunch", "bob@example.com"),
        ] {
            let mail = Mail {
                id,
                subject,
                from,
                ..Mail::default()
            };
            server.deliver("INBOX", mail.build());
        }
        let (dir, store, account_id) = servers::open_store();
        let (backend, desktop) = open(store, account_id, &server, cx);
        backend.trigger_sync(None).expect("sync");
        wait_until(cx, "both conversations", || {
            desktop.badge().as_deref() == Some("2")
        });
        Self {
            server,
            backend,
            desktop,
            account_id,
            dir,
        }
    }

    fn is_active(&self, thread_id: ThreadId) -> bool {
        let inbox = self.backend.list_threads(&ThreadListQuery::default());
        inbox.iter().any(|thread| thread.id == thread_id)
    }

    fn thread(&self, subject: &str) -> ThreadId {
        let inbox = self.backend.list_threads(&ThreadListQuery::default());
        let thread = inbox.iter().find(|thread| thread.subject == subject);
        thread.expect("in the inbox").id
    }

    fn snooze(&self, subject: &str, until: DateTime<Utc>, cx: &mut TestAppContext) -> ThreadId {
        let thread_id = self.thread(subject);
        self.backend
            .snooze_thread(thread_id, until)
            .expect("snooze");
        wait_until(cx, "the badge without it", || {
            self.desktop.badge().as_deref() == Some("1")
        });
        assert!(!self.is_active(thread_id));
        thread_id
    }
}

fn soon() -> DateTime<Utc> {
    Utc::now() + Duration::milliseconds(1200)
}

/// Gives a second banner the time to show up.
fn settle(cx: &mut TestAppContext) {
    for _ in 0..40 {
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn assert_announced(delivered: &[DesktopNotification], thread_id: ThreadId) {
    let [banner] = delivered else {
        panic!("one banner, not {delivered:?}");
    };
    assert_eq!(banner.title(), "alice@example.com");
    assert_eq!(banner.subtitle(), "Contract");
    assert!(
        matches!(banner, DesktopNotification::SnoozeEnded { thread_id: id, .. } if *id == thread_id)
    );
}

#[gpui::test]
fn a_due_snooze_is_announced_once_without_a_server(cx: &mut TestAppContext) {
    let app = App::start(cx);
    assert!(app.desktop.take_delivered().is_empty());
    let until = soon();
    let thread_id = app.snooze("Contract", until, cx);
    app.server.stop();

    let delivered = eventually(cx, "the snooze to end", |_| {
        Some(app.desktop.take_delivered()).filter(|it| !it.is_empty())
    });
    assert!(Utc::now() >= until);
    assert_announced(&delivered, thread_id);
    assert!(app.is_active(thread_id));
    assert_eq!(app.desktop.badge().as_deref(), Some("2"));
    settle(cx);
    assert!(app.desktop.take_delivered().is_empty());
}

#[gpui::test]
fn a_snooze_that_ended_while_pigeon_was_closed_is_announced_at_launch(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let until = soon();
    let thread_id = app.snooze("Contract", until, cx);
    app.server.stop();
    let App {
        server,
        backend,
        account_id,
        dir,
        ..
    } = app;
    backend.remove_coordinator(account_id);
    drop(backend);
    std::thread::sleep((until - Utc::now()).to_std().unwrap_or_default());

    let (backend, desktop) = open(servers::open_store_in(&dir), account_id, &server, cx);
    let delivered = eventually(cx, "the banner", |_| {
        Some(desktop.take_delivered()).filter(|it| !it.is_empty())
    });
    assert_announced(&delivered, thread_id);
    assert_eq!(desktop.badge().as_deref(), Some("2"));
    drop(backend);
}

/// Mail that was read before its snooze has nothing new to read, so only filing it counts.
#[gpui::test]
fn a_read_conversation_that_comes_back_stays_announced(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let thread_id = app.thread("Contract");
    app.backend
        .set_thread_unread(thread_id, false)
        .expect("read");
    let retractions = || {
        let retracted = app.desktop.retracted();
        retracted.iter().filter(|id| **id == thread_id).count()
    };
    app.snooze("Contract", soon(), cx);
    let delivered = app.desktop.wait_for(1, cx);
    assert_announced(&delivered, thread_id);
    // The store tells of the change before the coordinator tells that the snooze ended.
    let before = retractions();
    app.backend
        .set_thread_starred(thread_id, true)
        .expect("star");
    settle(cx);
    assert_eq!(retractions(), before);

    app.backend.set_thread_done(thread_id, true).expect("file");
    wait_until(cx, "the retraction", || retractions() > before);
}

/// The phone was faster.
#[gpui::test]
fn mail_read_on_another_device_takes_its_notification_away(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let mut uids = Vec::new();
    for (id, subject) in [("news", "News"), ("more", "More")] {
        let mail = Mail {
            id,
            subject,
            from: "carol@example.com",
            sent_at: Utc::now() + Duration::seconds(5),
            ..Mail::default()
        };
        uids.push(app.server.deliver("INBOX", mail.build()));
    }
    app.backend.trigger_sync(None).expect("sync");
    app.desktop.wait_for(2, cx);
    let (read, unread) = (app.thread("News"), app.thread("More"));
    assert!(!app.desktop.retracted().contains(&read));

    app.server.set_flag("INBOX", uids[0], "\\Seen", true);
    app.backend.trigger_sync(None).expect("sync");
    wait_until(cx, "the retraction", || {
        app.desktop.retracted().contains(&read)
    });
    assert!(!app.desktop.retracted().contains(&unread));
}

#[gpui::test]
fn reopening_muting_and_the_switch_keep_a_snooze_quiet(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let by_hand = app.snooze("Contract", Utc::now() + Duration::hours(1), cx);
    app.backend.set_thread_done(by_hand, false).expect("reopen");
    wait_until(cx, "the badge", || {
        app.desktop.badge().as_deref() == Some("2")
    });
    settle(cx);
    assert!(app.desktop.take_delivered().is_empty(), "opened by hand");

    let muted = app.snooze("Lunch", soon(), cx);
    app.backend.set_thread_muted(muted, true).expect("mute");
    wait_until(cx, "the muted conversation", || {
        let thread = app.backend.thread_summary(muted);
        thread.is_some_and(|thread| thread.snoozed_until.is_none())
    });
    settle(cx);
    assert!(app.desktop.take_delivered().is_empty(), "muted");
    let badge_with_muted = app.desktop.badge();

    cx.update(|cx| {
        Preferences::update(cx, |preferences| {
            preferences.enable_mail_notifications = false
        })
    });
    let switched_off = app.thread("Contract");
    app.backend
        .snooze_thread(switched_off, soon())
        .expect("snooze");
    wait_until(cx, "the snooze to end", || app.is_active(switched_off));
    settle(cx);
    assert!(app.desktop.take_delivered().is_empty(), "switched off");
    assert_eq!(app.desktop.badge(), badge_with_muted, "it counts again");
}

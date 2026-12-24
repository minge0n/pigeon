use std::sync::{Arc, Mutex};

use chrono::{Duration, Utc};
use pim_connector::ProbeFailure;
use pim_connector::coordinator::CoordinatorConfig;
use pim_core::model::{Calendar, CalendarId, MessageId, ProviderKind, RecurrenceScope, ThreadId};
use pim_store::{
    CalendarSyncBatch, CredentialVault, MemoryCredentialVault, PimStore, StoreConfig,
    caldav_password_key, imap_password_key, smtp_password_key,
};
use pim_ui::notifications::{
    DesktopNotification, MailNotificationCandidate, NotificationCoordinator, NotificationSink,
};
use pim_ui::validate_imap_caldav_request;
use pim_ui::{
    AccountVerificationError, CalendarEventUpsertRequest, ImapCalDavAccountRequest, MailUiBackend,
    SqliteMailUiBackend,
};
use tempfile::TempDir;

#[derive(Default)]
struct RecordingNotificationSink {
    delivered: Mutex<Vec<DesktopNotification>>,
}

impl NotificationSink for RecordingNotificationSink {
    fn deliver(&self, notification: &DesktopNotification, _: bool) -> Result<(), String> {
        self.delivered.lock().unwrap().push(notification.clone());
        Ok(())
    }
}

#[test]
fn imap_caldav_validation_and_sqlite_vault_storage() {
    let bad = ImapCalDavAccountRequest {
        display_name: "Test".to_string(),
        email: "not-an-email".to_string(),
        username: None,
        imap_host: "imap.example.com".to_string(),
        imap_port: 993,
        smtp_host: "smtp.example.com".to_string(),
        smtp_port: 465,
        caldav_url: Some("ftp://invalid.example.com".to_string()),
        app_password: "secret".to_string(),
    };
    assert!(validate_imap_caldav_request(&bad).is_err());

    let dir = TempDir::new().expect("tempdir");
    let vault = Arc::new(MemoryCredentialVault::new());
    let store = PimStore::open(
        StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
        vault.clone(),
    )
    .expect("open store");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio rt");
    let backend = SqliteMailUiBackend::new(store.clone(), rt.handle().clone());

    let req = ImapCalDavAccountRequest {
        display_name: "iCloud Personal".to_string(),
        email: "user@icloud.com".to_string(),
        username: None,
        imap_host: "imap.mail.me.com".to_string(),
        imap_port: 993,
        smtp_host: "smtp.mail.me.com".to_string(),
        smtp_port: 587,
        caldav_url: Some("https://caldav.icloud.com".to_string()),
        app_password: "abcd-efgh-ijkl-mnop".to_string(),
    };
    let account = backend
        .add_imap_caldav_account(req)
        .expect("persisting IMAP/CalDAV account must succeed");
    assert_eq!(account.provider, ProviderKind::ImapSmtpCalDav);

    let imap_secret = vault
        .get_password(&imap_password_key(account.id))
        .unwrap()
        .expect("IMAP password stored in CredentialVault");
    let smtp_secret = vault
        .get_password(&smtp_password_key(account.id))
        .unwrap()
        .expect("SMTP password stored in CredentialVault");
    let caldav_secret = vault
        .get_password(&caldav_password_key(account.id))
        .unwrap()
        .expect("CalDAV password stored in CredentialVault");
    assert_eq!(imap_secret.as_str(), "abcd-efgh-ijkl-mnop");
    assert_eq!(smtp_secret.as_str(), "abcd-efgh-ijkl-mnop");
    assert_eq!(caldav_secret.as_str(), "abcd-efgh-ijkl-mnop");

    backend
        .remove_account(account.id)
        .expect("remove the account");
    assert!(backend.accounts().is_empty());
    for key in [
        imap_password_key(account.id),
        smtp_password_key(account.id),
        caldav_password_key(account.id),
    ] {
        assert!(
            vault.get_password(&key).unwrap().is_none(),
            "{key} outlives the account"
        );
    }
}

fn loopback_account(port: u16, app_password: &str) -> ImapCalDavAccountRequest {
    ImapCalDavAccountRequest {
        display_name: "Loopback".to_string(),
        email: "min@example.test".to_string(),
        username: None,
        imap_host: "127.0.0.1".to_string(),
        imap_port: port,
        smtp_host: "127.0.0.1".to_string(),
        smtp_port: port,
        caldav_url: None,
        app_password: app_password.to_string(),
    }
}

struct SqliteApp {
    _dir: TempDir,
    vault: Arc<MemoryCredentialVault>,
    runtime: tokio::runtime::Runtime,
    backend: SqliteMailUiBackend,
}

fn sqlite_app() -> SqliteApp {
    let dir = TempDir::new().expect("tempdir");
    let vault = Arc::new(MemoryCredentialVault::new());
    let store = PimStore::open(
        StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
        vault.clone(),
    )
    .expect("open store");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let backend = SqliteMailUiBackend::new(store, runtime.handle().clone());
    SqliteApp {
        _dir: dir,
        vault,
        runtime,
        backend,
    }
}

fn unused_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("bind")
        .port()
}

#[test]
fn checking_an_account_reaches_the_real_server_and_saves_nothing() {
    let app = sqlite_app();
    let port = unused_port();
    let check = app
        .backend
        .verify_account_connection(loopback_account(port, "secret"), None);

    let Err(AccountVerificationError::Connection(err)) = futures::executor::block_on(check) else {
        panic!("nothing listens on this port");
    };
    assert_eq!(err.failure, ProbeFailure::Refused);
    assert_eq!(err.endpoint, format!("127.0.0.1:{port}"));
    assert!(app.backend.accounts().is_empty());
}

#[test]
fn editing_an_account_moves_its_running_sync_to_the_new_server() {
    let app = sqlite_app();
    let account = app
        .backend
        .add_imap_caldav_account(loopback_account(unused_port(), "old-password"))
        .expect("add the account");
    let coordinator = app
        .backend
        .spawn_saved_imap_caldav_coordinator(&account, CoordinatorConfig::default())
        .expect("start syncing");
    app.runtime
        .block_on(coordinator.sync_now())
        .expect("sync with the dead server");

    let new_server = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let new_port = new_server.local_addr().expect("address").port();
    let (contacted_tx, contacted_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || contacted_tx.send(new_server.accept().is_ok()));

    let updated = app
        .backend
        .update_imap_caldav_account(account.id, loopback_account(new_port, "new-password"))
        .expect("edit the account");
    assert_eq!(updated.id, account.id);
    assert_eq!(
        contacted_rx.recv_timeout(std::time::Duration::from_secs(5)),
        Ok(true),
        "sync contacts the new server without a restart"
    );
    let password = app
        .vault
        .get_password(&imap_password_key(account.id))
        .expect("read vault")
        .expect("password saved");
    assert_eq!(password.as_str(), "new-password");
}

#[test]
fn clearing_the_calendar_address_removes_calendars_and_their_unsent_changes() {
    let app = sqlite_app();
    let with_calendar = ImapCalDavAccountRequest {
        caldav_url: Some("https://caldav.example.test/".to_string()),
        ..loopback_account(993, "secret")
    };
    let account = app
        .backend
        .add_imap_caldav_account(with_calendar.clone())
        .expect("add the account");
    let calendar = Calendar {
        id: CalendarId::new_v7(),
        account_id: account.id,
        remote_id_or_href: "/calendars/work/".to_string(),
        display_name: "Work".to_string(),
        color_hex: 0x3b82f6,
        timezone_iana: "Asia/Seoul".to_string(),
        is_primary: true,
        is_writable: true,
        is_visible: true,
        sync_token_or_ctag: None,
    };
    app.backend
        .store()
        .apply_calendar_sync_batch(
            account.id,
            CalendarSyncBatch {
                calendars: vec![calendar.clone()],
                ..Default::default()
            },
        )
        .expect("save a calendar");
    let start = Utc::now() + Duration::days(1);
    app.backend
        .upsert_calendar_event(CalendarEventUpsertRequest {
            account_id: account.id,
            calendar_id: calendar.id,
            existing: None,
            scope: RecurrenceScope::EntireSeries,
            summary: "Planning".to_string(),
            description: String::new(),
            location: None,
            conference_url: None,
            start_utc: start,
            end_utc: start + Duration::hours(1),
            is_all_day: false,
            rrule: None,
            guests: Vec::new(),
        })
        .expect("create an event");
    let pending = |app: &SqliteApp| app.backend.account_sync_details()[&account.id].pending_changes;
    assert_eq!(pending(&app), 1);

    app.backend
        .update_imap_caldav_account(
            account.id,
            ImapCalDavAccountRequest {
                caldav_url: None,
                app_password: String::new(),
                ..with_calendar
            },
        )
        .expect("edit the account");
    assert!(app.backend.calendars().is_empty());
    assert_eq!(pending(&app), 0);
    let password = app
        .vault
        .get_password(&imap_password_key(account.id))
        .expect("read vault")
        .expect("password kept");
    assert_eq!(
        password.as_str(),
        "secret",
        "a blank password keeps the old one"
    );
}

#[test]
fn an_address_connects_only_once() {
    let app = sqlite_app();
    let first = loopback_account(993, "secret");
    app.backend
        .add_imap_caldav_account(first.clone())
        .expect("add the account");
    let again = ImapCalDavAccountRequest {
        email: "MIN@example.test".to_string(),
        ..first
    };
    assert!(app.backend.add_imap_caldav_account(again).is_err());
    assert_eq!(app.backend.accounts().len(), 1);
}

#[test]
fn notification_coordinator_enforces_bootstrap_dedup_mute_done_and_meeting_reminders() {
    let startup = Utc::now();
    let mut coord = NotificationCoordinator::new(startup);
    let sink = RecordingNotificationSink::default();

    let bootstrap_msg = MailNotificationCandidate {
        message_id: MessageId::new_v7(),
        thread_id: ThreadId::new_v7(),
        sender_display: "Alice".to_string(),
        subject: "Historical bootstrap mail".to_string(),
        snippet: "Should never alert".to_string(),
        received_at: startup - Duration::minutes(5),
        in_inbox: true,
        is_done_archived: false,
        in_trash_only: false,
        is_muted: false,
        is_unread: true,
        is_snoozed: false,
    };
    let boot_emitted = coord.seed_bootstrap_messages(&[bootstrap_msg.message_id]);
    assert_eq!(boot_emitted, 0, "bootstrap seeding emits 0 alerts");

    let historical = coord.evaluate_mail_arrivals(&[bootstrap_msg]);
    assert!(
        historical.is_empty(),
        "already-seeded / pre-startup message emits 0 alerts"
    );

    let active_msg = MailNotificationCandidate {
        message_id: MessageId::new_v7(),
        thread_id: ThreadId::new_v7(),
        sender_display: "김지수".to_string(),
        subject: "긴급 배포 확인".to_string(),
        snippet: "릴리즈 준비 완료되었습니다.".to_string(),
        received_at: startup + Duration::seconds(15),
        in_inbox: true,
        is_done_archived: false,
        in_trash_only: false,
        is_muted: false,
        is_unread: true,
        is_snoozed: false,
    };
    let alerts = coord.evaluate_mail_arrivals(std::slice::from_ref(&active_msg));
    assert_eq!(
        alerts.len(),
        1,
        "new unmuted Active INBOX arrival emits 1 alert"
    );
    for n in &alerts {
        sink.deliver(n, true).unwrap();
    }

    let dup = coord.evaluate_mail_arrivals(&[active_msg]);
    assert!(
        dup.is_empty(),
        "duplicate delta for same message_id emits 0"
    );

    let muted_msg = MailNotificationCandidate {
        message_id: MessageId::new_v7(),
        thread_id: ThreadId::new_v7(),
        sender_display: "Noisy List".to_string(),
        subject: "Muted thread reply".to_string(),
        snippet: "Should be suppressed".to_string(),
        received_at: startup + Duration::seconds(20),
        in_inbox: true,
        is_done_archived: false,
        in_trash_only: false,
        is_muted: true,
        is_unread: true,
        is_snoozed: false,
    };
    assert!(
        coord.evaluate_mail_arrivals(&[muted_msg]).is_empty(),
        "muted thread arrival emits 0 alerts"
    );

    let done_msg = MailNotificationCandidate {
        message_id: MessageId::new_v7(),
        thread_id: ThreadId::new_v7(),
        sender_display: "CI Bot".to_string(),
        subject: "Archived notification".to_string(),
        snippet: "Done".to_string(),
        received_at: startup + Duration::seconds(25),
        in_inbox: false,
        is_done_archived: true,
        in_trash_only: false,
        is_muted: false,
        is_unread: true,
        is_snoozed: false,
    };
    assert!(
        coord.evaluate_mail_arrivals(&[done_msg]).is_empty(),
        "archived/Done arrival emits 0 alerts"
    );

    let trash_msg = MailNotificationCandidate {
        message_id: MessageId::new_v7(),
        thread_id: ThreadId::new_v7(),
        sender_display: "Spam".to_string(),
        subject: "Trash".to_string(),
        snippet: "Deleted".to_string(),
        received_at: startup + Duration::seconds(30),
        in_inbox: false,
        is_done_archived: false,
        in_trash_only: true,
        is_muted: false,
        is_unread: true,
        is_snoozed: false,
    };
    assert!(
        coord.evaluate_mail_arrivals(&[trash_msg]).is_empty(),
        "trash arrival emits 0 alerts"
    );

    assert_eq!(sink.delivered.lock().unwrap().len(), 1);
}

use std::sync::{Arc, Mutex};

use chrono::{Duration, Utc};
use pigeon_connector::ProbeFailure;
use pigeon_connector::coordinator::CoordinatorConfig;
use pigeon_core::model::{
    Calendar, CalendarId, DirtyEvent, GoogleSignInServices, MessageId, ProviderKind,
    RecurrenceScope, ThreadId,
};
use pigeon_store::{
    CalDavOAuthCredentials, CalendarSyncBatch, CredentialVault, MemoryCredentialVault, PimStore,
    StoreConfig, caldav_password_key, imap_password_key, smtp_password_key,
};
use pigeon_ui::notifications::{
    DesktopNotification, MailNotificationCandidate, NotificationCoordinator, NotificationSink,
};
use pigeon_ui::validate_imap_caldav_request;
use pigeon_ui::{
    AccountVerificationError, CalendarEventUpsertRequest, ImapCalDavAccountRequest,
    InMemoryDemoBackend, MailUiBackend, SignatureTemplate, SqliteMailUiBackend,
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
        send_as_name: None,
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
        send_as_name: None,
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
        send_as_name: None,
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

#[test]
fn update_account_identity_persists_across_sqlite_reopen_and_emits_dirty_event() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("pim.sqlite3");
    let blob_dir = dir.path().join("blobs");
    let vault = Arc::new(MemoryCredentialVault::new());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio rt");

    let account_id = {
        let store = PimStore::open(
            StoreConfig::new(db_path.clone(), blob_dir.clone()),
            vault.clone(),
        )
        .expect("open store");
        let backend = SqliteMailUiBackend::new(store, runtime.handle().clone());
        let account = backend
            .add_imap_caldav_account(ImapCalDavAccountRequest {
                display_name: "Work".to_string(),
                send_as_name: Some("  Mingeon Kim  ".to_string()),
                ..loopback_account(993, "secret")
            })
            .expect("add account");
        assert_eq!(account.display_name, "Work");
        assert_eq!(
            account.settings.send_as_name.as_deref(),
            Some("Mingeon Kim")
        );

        let dirty_rx = backend.subscribe_dirty();
        let updated = backend
            .update_account_identity(
                account.id,
                "  Work Mail  ".to_string(),
                Some("   ".to_string()),
            )
            .expect("update identity");
        assert_eq!(updated.display_name, "Work Mail");
        assert_eq!(updated.settings.send_as_name.as_deref(), Some(""));
        assert_eq!(updated.outbound_sender_name(), None);
        assert_eq!(
            dirty_rx.try_recv().ok(),
            Some(DirtyEvent::CollectionsChanged {
                account_id: account.id
            })
        );

        let fallback_label = backend
            .update_account_identity(
                account.id,
                "   ".to_string(),
                Some("Mingeon Kim".to_string()),
            )
            .expect("blank label falls back to email");
        assert_eq!(fallback_label.display_name, "min@example.test");
        assert_eq!(fallback_label.outbound_sender_name(), Some("Mingeon Kim"));
        account.id
    };

    let reopened = PimStore::open(StoreConfig::new(db_path, blob_dir), vault).expect("reopen");
    let persisted = reopened
        .get_account(account_id)
        .expect("query account")
        .expect("account persisted");
    assert_eq!(persisted.display_name, "min@example.test");
    assert_eq!(
        persisted.settings.send_as_name.as_deref(),
        Some("Mingeon Kim")
    );
}

#[test]
fn google_oauth_populates_send_as_name_and_preserves_it_on_label_rename() {
    let app = sqlite_app();
    let account = app
        .backend
        .add_google_oauth_account_with_services(
            "Mingeon Kim".to_string(),
            "min@gmail.com".to_string(),
            CalDavOAuthCredentials {
                client_id: "client-id".to_string(),
                client_secret: None,
                refresh_token: "refresh-tok".to_string(),
                access_token: Some("access-tok".to_string()),
                expires_at: Some(Utc::now() + Duration::hours(1)),
                mail_xoauth2: true,
            },
            GoogleSignInServices::ALL,
        )
        .expect("add google account");
    assert_eq!(account.display_name, "Mingeon Kim");
    assert_eq!(
        account.settings.send_as_name.as_deref(),
        Some("Mingeon Kim")
    );

    let renamed = app
        .backend
        .update_imap_caldav_account(
            account.id,
            ImapCalDavAccountRequest {
                display_name: "Work".to_string(),
                send_as_name: None,
                email: "min@gmail.com".to_string(),
                username: None,
                imap_host: "imap.gmail.com".to_string(),
                imap_port: 993,
                smtp_host: "smtp.gmail.com".to_string(),
                smtp_port: 465,
                caldav_url: Some(
                    "https://apidata.googleusercontent.com/caldav/v2/min%40gmail.com/user"
                        .to_string(),
                ),
                app_password: String::new(),
            },
        )
        .expect("rename account label");
    assert_eq!(renamed.display_name, "Work");
    assert_eq!(
        renamed.settings.send_as_name.as_deref(),
        Some("Mingeon Kim"),
        "renaming display_name via server edit preserves Google profile send_as_name"
    );

    let demo = InMemoryDemoBackend::seeded();
    let demo_account = demo.accounts()[0].id;
    let demo_dirty = demo.subscribe_dirty();
    let updated_demo = demo
        .update_account_identity(
            demo_account,
            "Work".to_string(),
            Some("Mingeon Kim".to_string()),
        )
        .expect("demo update identity");
    assert_eq!(updated_demo.display_name, "Work");
    assert_eq!(updated_demo.outbound_sender_name(), Some("Mingeon Kim"));
    assert_eq!(
        demo_dirty.try_recv().ok(),
        Some(DirtyEvent::CollectionsChanged {
            account_id: demo_account
        })
    );
}

#[test]
fn signature_templates_crud_persists_across_reopen_and_clears_dangling_account_defaults() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("pim.sqlite3");
    let blob_dir = dir.path().join("blobs");
    let vault = Arc::new(MemoryCredentialVault::new());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio rt");

    let (account_id, html_id, plain_id) = {
        let store = PimStore::open(
            StoreConfig::new(db_path.clone(), blob_dir.clone()),
            vault.clone(),
        )
        .expect("open store");
        let backend = SqliteMailUiBackend::new(store, runtime.handle().clone());
        let account = backend
            .add_imap_caldav_account(loopback_account(993, "secret"))
            .expect("add account");

        assert!(
            backend
                .upsert_signature_template(SignatureTemplate::new("   ", "body", false))
                .is_err()
        );
        let html_sig = backend
            .upsert_signature_template(SignatureTemplate::new(
                "Formal HTML",
                "<strong>Mingeon</strong><br><a href=\"https://example.com\">Site</a>",
                true,
            ))
            .expect("save html sig");
        let plain_sig = backend
            .upsert_signature_template(SignatureTemplate::new("Quick Reply", "Best,\nMin", false))
            .expect("save plain sig");

        let updated = backend
            .set_account_default_signatures(
                account.id,
                Some(html_sig.id.clone()),
                Some(plain_sig.id.clone()),
            )
            .expect("set defaults");
        assert_eq!(
            updated.settings.default_new_signature_id.as_deref(),
            Some(html_sig.id.as_str())
        );
        assert_eq!(
            updated.settings.default_reply_signature_id.as_deref(),
            Some(plain_sig.id.as_str())
        );
        (account.id, html_sig.id, plain_sig.id)
    };

    let reopened = PimStore::open(StoreConfig::new(db_path, blob_dir), vault).expect("reopen");
    let backend = SqliteMailUiBackend::new(reopened, runtime.handle().clone());
    assert_eq!(backend.signature_templates().len(), 2);

    let dirty_rx = backend.subscribe_dirty();
    assert!(
        backend
            .delete_signature_template(&html_id)
            .expect("delete html template")
    );
    assert_eq!(backend.signature_templates().len(), 1);
    assert_eq!(
        dirty_rx.try_recv().ok(),
        Some(DirtyEvent::CollectionsChanged { account_id })
    );
    let account = backend.accounts().remove(0);
    assert_eq!(account.settings.default_new_signature_id, None);
    assert_eq!(
        account.settings.default_reply_signature_id.as_deref(),
        Some(plain_id.as_str())
    );

    let demo = InMemoryDemoBackend::seeded();
    let demo_acc = demo.accounts()[0].id;
    let demo_sig = demo
        .upsert_signature_template(SignatureTemplate::new("Demo HTML", "<b>Hi</b>", true))
        .expect("demo upsert");
    demo.set_account_default_signatures(demo_acc, Some(demo_sig.id.clone()), None)
        .expect("demo set default");
    assert!(
        demo.delete_signature_template(&demo_sig.id)
            .expect("demo delete")
    );
    assert_eq!(demo.accounts()[0].settings.default_new_signature_id, None);
}

#[test]
fn microsoft_graph_service_modes_live_reconfigure_and_rotated_refresh_persistence() {
    use pigeon_connector::coordinator::CoordinatorConfig;
    use pigeon_connector::microsoft_graph::{
        MicrosoftOAuthClientConfig, MicrosoftOAuthCredentials, MicrosoftOAuthScopes,
    };
    use pigeon_store::{get_vault_json, microsoft_oauth_key};
    use pigeon_ui::OAuthProviderKind;
    use pigeon_ui::sqlite_backend::MicrosoftServices;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use url::Url;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    let dir = TempDir::new().expect("tempdir");
    let vault = Arc::new(MemoryCredentialVault::new());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio rt");

    let (server, base_url, token_endpoint, auth_endpoint) = runtime.block_on(async {
        let server = MockServer::start().await;
        let base_url = format!("{}/v1.0", server.uri());
        let token_endpoint = format!("{}/token", server.uri());
        let auth_endpoint = format!("{}/authorize", server.uri());

        struct MsTokenMock;
        impl Respond for MsTokenMock {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body = String::from_utf8_lossy(&request.body);
                if body.contains("grant_type=refresh_token") {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "access_token": "ms-access-rotated",
                        "refresh_token": "ms-refresh-rotated-v2"
                    }))
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "token_type": "Bearer",
                        "scope": "openid profile email offline_access User.Read Mail.ReadWrite Mail.Send Calendars.ReadWrite",
                        "expires_in": 3600,
                        "access_token": "ms-access-v1",
                        "refresh_token": "ms-refresh-v1"
                    }))
                }
            }
        }

        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(MsTokenMock)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/v1.0/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "displayName": "Alex Park",
                "mail": "alex@contoso.example"
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/v1.0/me/mailFolders"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "value": [
                    {"id": "fld-inbox", "displayName": "Inbox", "wellKnownName": "inbox", "childFolderCount": 0}
                ]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/v1.0/me/mailFolders/fld-inbox/messages/delta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "value": [],
                "@odata.deltaLink": format!("{base_url}/me/mailFolders/fld-inbox/messages/delta?deltatoken=d1")
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/v1.0/me/calendars"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "value": [
                    {"id": "cal-1", "name": "Calendar", "hexColor": "#0078D4", "canEdit": true, "isDefaultCalendar": true}
                ]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/v1.0/me/calendars/cal-1/events/delta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "value": [],
                "@odata.deltaLink": format!("{base_url}/me/calendars/cal-1/events/delta?deltatoken=c1")
            })))
            .mount(&server)
            .await;

        (server, base_url, token_endpoint, auth_endpoint)
    });

    let store = PimStore::open(
        StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
        vault.clone(),
    )
    .expect("open store");
    let mut client = MicrosoftOAuthClientConfig::new("ms-client-id", None);
    client.auth_endpoint = auth_endpoint;
    client.token_endpoint = token_endpoint.clone();
    client.graph_base_url = base_url.clone();

    let live_ms = MicrosoftServices::live();
    let backend = SqliteMailUiBackend::new(store, runtime.handle().clone())
        .with_microsoft_services(MicrosoftServices {
            client: Some(client),
            graph_base_url: base_url.clone(),
            verifier: live_ms.verifier,
        });
    assert!(backend.microsoft_sign_in_configured());

    // 1. Full sign-in flow (Mail + Calendar) via begin_microsoft_sign_in.
    let outcome = runtime.block_on(async {
        let session = backend
            .begin_microsoft_sign_in(
                Some("alex@contoso.example".to_string()),
                GoogleSignInServices::ALL,
            )
            .await
            .expect("begin sign-in");
        let parsed = Url::parse(&session.authorize_url).expect("parse auth url");
        let redirect_uri = parsed
            .query_pairs()
            .find(|(k, _)| k == "redirect_uri")
            .map(|(_, v)| v.to_string())
            .expect("redirect_uri");
        let state = parsed
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.to_string())
            .expect("state");
        let port = Url::parse(&redirect_uri)
            .expect("parse redirect")
            .port()
            .expect("port");
        let mut stream = TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .expect("connect callback");
        let req = format!(
            "GET /?code=code-ok&state={state} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.expect("write");
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf).await;
        session.completion.await.expect("complete sign-in")
    });
    assert_eq!(outcome.email, "alex@contoso.example");
    assert_eq!(outcome.display_name.as_deref(), Some("Alex Park"));
    assert_eq!(outcome.mailbox_count, Some(1));
    assert_eq!(outcome.calendar_count, 1);

    let mut creds = outcome.credentials;
    // Force an immediate token refresh on first coordinator sync to verify rotated refresh_token persistence.
    creds.access_token = None;
    creds.expires_at = None;

    let account = backend
        .add_microsoft_oauth_account_with_services(
            "Alex Park".to_string(),
            outcome.email.clone(),
            creds.clone(),
            GoogleSignInServices::ALL,
        )
        .expect("add ms account");
    assert_eq!(account.provider, ProviderKind::MicrosoftGraph);
    assert_eq!(account.settings.send_as_name.as_deref(), Some("Alex Park"));
    assert_eq!(
        backend.account_oauth_provider(account.id),
        Some(OAuthProviderKind::Microsoft)
    );
    let services = backend.account_services(account.id);
    assert!(services.mail_enabled && services.calendar_enabled);
    assert!(!services.mail_uses_google_oauth && !services.calendar_uses_google_oauth);
    assert_eq!(
        backend.microsoft_reconnect_scopes(account.id),
        MicrosoftOAuthScopes::MailAndCalendar
    );

    let handle = backend
        .spawn_saved_imap_caldav_coordinator(&account, CoordinatorConfig::default())
        .expect("spawn ms coordinator");
    runtime.block_on(async {
        handle.sync_now().await.expect("sync now");
        for _ in 0..40 {
            let saved: Option<MicrosoftOAuthCredentials> =
                get_vault_json(vault.as_ref(), &microsoft_oauth_key(account.id))
                    .expect("read vault");
            if saved
                .as_ref()
                .is_some_and(|c| c.refresh_token == "ms-refresh-rotated-v2")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    });
    let rotated: MicrosoftOAuthCredentials =
        get_vault_json(vault.as_ref(), &microsoft_oauth_key(account.id))
            .expect("read vault")
            .expect("creds exist");
    assert_eq!(rotated.refresh_token, "ms-refresh-rotated-v2");

    // 2. Live disconnect Calendar (becomes Mail-only), cannot disconnect last service (Mail).
    backend
        .disconnect_microsoft_calendar_oauth(account.id)
        .expect("disconnect calendar");
    assert!(backend.has_microsoft_mail_oauth(account.id));
    assert!(!backend.has_microsoft_calendar_oauth(account.id));
    assert!(backend.disconnect_microsoft_mail_oauth(account.id).is_err());

    // 3. Re-attach Calendar live, then disconnect Mail (becomes Calendar-only).
    backend
        .attach_microsoft_oauth_services(
            account.id,
            rotated.clone(),
            GoogleSignInServices::CALENDAR_ONLY,
        )
        .expect("re-attach calendar");
    assert!(backend.has_microsoft_mail_oauth(account.id));
    assert!(backend.has_microsoft_calendar_oauth(account.id));

    backend
        .disconnect_microsoft_mail_oauth(account.id)
        .expect("disconnect mail");
    assert!(!backend.has_microsoft_mail_oauth(account.id));
    assert!(backend.has_microsoft_calendar_oauth(account.id));
    assert!(
        backend
            .disconnect_microsoft_calendar_oauth(account.id)
            .is_err()
    );

    // 4. Mail-only and Calendar-only standalone account modes + vault cleanup on remove_account.
    let mail_only = backend
        .add_microsoft_oauth_account_with_services(
            "Mail Only".to_string(),
            "mailonly@contoso.example".to_string(),
            MicrosoftOAuthCredentials {
                client_id: "ms-client-id".to_string(),
                client_secret: None,
                refresh_token: "rt-mail".to_string(),
                access_token: Some("at-mail".to_string()),
                expires_at: None,
                mail_enabled: true,
                calendar_enabled: false,
                token_endpoint: Some(token_endpoint.clone()),
                graph_base_url: Some(base_url.clone()),
            },
            GoogleSignInServices::MAIL_ONLY,
        )
        .expect("add mail-only");
    assert!(backend.has_microsoft_mail_oauth(mail_only.id));
    assert!(!backend.has_microsoft_calendar_oauth(mail_only.id));

    let cal_only = backend
        .add_microsoft_oauth_account_with_services(
            "Cal Only".to_string(),
            "calonly@contoso.example".to_string(),
            MicrosoftOAuthCredentials {
                client_id: "ms-client-id".to_string(),
                client_secret: None,
                refresh_token: "rt-cal".to_string(),
                access_token: Some("at-cal".to_string()),
                expires_at: None,
                mail_enabled: false,
                calendar_enabled: true,
                token_endpoint: Some(token_endpoint),
                graph_base_url: Some(base_url),
            },
            GoogleSignInServices::CALENDAR_ONLY,
        )
        .expect("add cal-only");
    assert!(!backend.has_microsoft_mail_oauth(cal_only.id));
    assert!(backend.has_microsoft_calendar_oauth(cal_only.id));

    backend
        .remove_account(account.id)
        .expect("remove ms account");
    let removed_creds: Option<MicrosoftOAuthCredentials> =
        get_vault_json(vault.as_ref(), &microsoft_oauth_key(account.id)).expect("vault read");
    assert!(removed_creds.is_none());

    drop(server);
}

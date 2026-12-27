#[allow(dead_code)]
#[path = "support/imap_server.rs"]
mod imap_server;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use chrono::Utc;
use pigeon_connector::PimStoreMailAdapter;
use pigeon_connector::coordinator::{AccountCoordinator, CoordinatorConfig, CoordinatorConnection};
use pigeon_connector::driver::ConnectorError;
use pigeon_connector::google_api::{GmailApiConfig, GmailApiDriver, GoogleHttpConfig};
use pigeon_connector::google_cal_oauth::BearerTokenProvider;
use pigeon_connector::imap_smtp::ImapIdleConfig;
use pigeon_connector::microsoft_graph::{
    MicrosoftGraphMailConfig, MicrosoftGraphMailDriver, MicrosoftOAuthClientConfig,
    MicrosoftOAuthScopes, MicrosoftOAuthTokenSource, MicrosoftOAuthTokens,
};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, CalendarCapabilities, DirtyEvent, InboxFilterMode,
    ProviderCapabilities, ProviderKind, PushTransportMode, SyncCursor, SyncState,
};
use pigeon_store::{MemoryCredentialVault, PimStore, StoreConfig, ThreadListQuery};
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use wiremock::matchers::{body_string_contains, method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};
use zeroize::Zeroizing;

struct StaticToken(String);

#[async_trait]
impl BearerTokenProvider for StaticToken {
    async fn bearer_token(&self) -> Result<Zeroizing<String>, ConnectorError> {
        Ok(Zeroizing::new(self.0.clone()))
    }

    async fn invalidate_and_refresh(&self) -> Result<Zeroizing<String>, ConnectorError> {
        Ok(Zeroizing::new(self.0.clone()))
    }
}

#[derive(Clone)]
enum MockImapAuthBehavior {
    AcceptExpectedToken(String),
    RejectNoAlert(String),
}

struct MockIdleImapServer {
    addr: SocketAddr,
    ca_der: Vec<u8>,
    commands: Arc<Mutex<Vec<String>>>,
    push_tx: broadcast::Sender<String>,
    handle: JoinHandle<()>,
}

impl MockIdleImapServer {
    async fn start(auth_behavior: MockImapAuthBehavior) -> Self {
        let (ca_der, acceptor) = imap_server::loopback_tls();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock IDLE IMAP server");
        let addr = listener.local_addr().expect("mock IMAP addr");
        let commands = Arc::new(Mutex::new(Vec::new()));
        let (push_tx, _) = broadcast::channel::<String>(32);

        let commands_bg = Arc::clone(&commands);
        let push_tx_bg = push_tx.clone();
        let handle = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let auth_behavior = auth_behavior.clone();
                let commands = Arc::clone(&commands_bg);
                let mut push_rx = push_tx_bg.subscribe();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let (read_half, mut write_half) = tokio::io::split(tls);
                    let mut reader = BufReader::new(read_half);
                    if write_half
                        .write_all(
                            b"* OK [CAPABILITY IMAP4rev1 IDLE AUTH=XOAUTH2 SASL-IR] Mock IDLE IMAP ready\r\n",
                        )
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let _ = write_half.flush().await;

                    loop {
                        let mut line = String::new();
                        let Ok(n) = reader.read_line(&mut line).await else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let mut parts = trimmed.splitn(3, ' ');
                        let Some(tag) = parts.next() else { continue };
                        let Some(cmd) = parts.next() else { continue };
                        let rest = parts.next().unwrap_or("");
                        let cmd_upper = cmd.to_ascii_uppercase();
                        commands
                            .lock()
                            .expect("commands lock")
                            .push(format!("{cmd_upper} {rest}").trim().to_string());

                        match cmd_upper.as_str() {
                            "CAPABILITY" => {
                                let _ = write_half
                                    .write_all(
                                        format!(
                                            "* CAPABILITY IMAP4rev1 IDLE AUTH=XOAUTH2 SASL-IR\r\n{tag} OK CAPABILITY completed\r\n"
                                        )
                                        .as_bytes(),
                                    )
                                    .await;
                            }
                            "AUTHENTICATE" => {
                                let b64 = rest
                                    .split_whitespace()
                                    .nth(1)
                                    .unwrap_or_default()
                                    .to_string();
                                let decoded = BASE64_STANDARD
                                    .decode(b64.as_bytes())
                                    .ok()
                                    .and_then(|b| String::from_utf8(b).ok())
                                    .unwrap_or_default();
                                match &auth_behavior {
                                    MockImapAuthBehavior::AcceptExpectedToken(expected) => {
                                        if decoded.contains(&format!("auth=Bearer {expected}")) {
                                            let _ = write_half
                                                .write_all(
                                                    format!("{tag} OK AUTHENTICATE completed\r\n")
                                                        .as_bytes(),
                                                )
                                                .await;
                                        } else {
                                            let _ = write_half
                                                .write_all(
                                                    format!("{tag} NO [AUTHENTICATIONFAILED] wrong bearer token\r\n")
                                                        .as_bytes(),
                                                )
                                                .await;
                                        }
                                    }
                                    MockImapAuthBehavior::RejectNoAlert(alert) => {
                                        let _ = write_half
                                            .write_all(
                                                format!("{tag} NO [ALERT] {alert}\r\n").as_bytes(),
                                            )
                                            .await;
                                    }
                                }
                            }
                            "EXAMINE" => {
                                let _ = write_half
                                    .write_all(
                                        format!(
                                            "* 1 EXISTS\r\n* OK [UIDVALIDITY 42] ok\r\n* OK [UIDNEXT 2] ok\r\n{tag} OK [READ-ONLY] EXAMINE completed\r\n"
                                        )
                                        .as_bytes(),
                                    )
                                    .await;
                            }
                            "IDLE" => {
                                if write_half.write_all(b"+ idling\r\n").await.is_err() {
                                    break;
                                }
                                let _ = write_half.flush().await;
                                loop {
                                    let mut done_line = String::new();
                                    tokio::select! {
                                        push = push_rx.recv() => {
                                            if let Ok(event) = push {
                                                let _ = write_half.write_all(event.as_bytes()).await;
                                                let _ = write_half.flush().await;
                                            }
                                        }
                                        read = reader.read_line(&mut done_line) => {
                                            if matches!(read, Ok(0) | Err(_)) {
                                                return;
                                            }
                                            let _ = write_half
                                                .write_all(format!("{tag} OK IDLE terminated\r\n").as_bytes())
                                                .await;
                                            break;
                                        }
                                    }
                                }
                            }
                            "LOGOUT" => {
                                let _ = write_half
                                    .write_all(
                                        format!("* BYE\r\n{tag} OK LOGOUT completed\r\n")
                                            .as_bytes(),
                                    )
                                    .await;
                                let _ = write_half.flush().await;
                                return;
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

        Self {
            addr,
            ca_der,
            commands,
            push_tx,
            handle,
        }
    }

    fn idle_config(&self, email: &str) -> ImapIdleConfig {
        ImapIdleConfig::new(email, "127.0.0.1")
            .with_endpoint("127.0.0.1", self.addr.port())
            .with_server_name_override("localhost")
            .with_custom_ca_der(self.ca_der.clone())
            .with_connect_timeout(Duration::from_secs(5))
            .with_command_timeout(Duration::from_secs(5))
    }

    fn emit_exists(&self, count: u32) {
        let _ = self.push_tx.send(format!("* {count} EXISTS\r\n"));
    }

    fn commands(&self) -> Vec<String> {
        self.commands.lock().expect("commands").clone()
    }
}

impl Drop for MockIdleImapServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn open_test_store() -> (PimStore, TempDir) {
    let dir = TempDir::new().expect("tempdir");
    let store = PimStore::open(
        StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
        Arc::new(MemoryCredentialVault::new()),
    )
    .expect("open store");
    (store, dir)
}

fn seed_account(store: &PimStore, provider: ProviderKind, email: &str) -> Account {
    let account = Account {
        id: AccountId::new_v7(),
        provider,
        primary_email: email.to_string(),
        display_name: "Test User".to_string(),
        accent_color_hex: 0x3b82f6,
        mail_sync_cursor: SyncCursor::None,
        mail_capabilities: match provider {
            ProviderKind::GoogleApi => ProviderCapabilities::google_api_default(),
            ProviderKind::MicrosoftGraph => ProviderCapabilities::microsoft_graph_default(),
            ProviderKind::ImapSmtpCalDav => ProviderCapabilities::imap_smtp_default(),
        },
        cal_capabilities: CalendarCapabilities::google_api_default(),
        settings: AccountSettings::default(),
        created_at: Utc::now(),
    };
    store.upsert_account(&account).expect("seed account");
    account
}

fn fast_http_config() -> GoogleHttpConfig {
    GoogleHttpConfig {
        timeout: Duration::from_secs(5),
        max_retries: 2,
        retry_base_delay: Duration::from_millis(20),
    }
}

fn active_threads(
    store: &PimStore,
    account_id: AccountId,
) -> Vec<pigeon_core::model::ThreadSummary> {
    store
        .list_threads(&ThreadListQuery {
            account_id: Some(account_id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 100,
            cursor: None,
        })
        .map(|page| page.items)
        .unwrap_or_default()
}

fn gmail_full_json(id: &str, thread_id: &str, subject: &str, body: &str) -> serde_json::Value {
    json!({
        "id": id,
        "threadId": thread_id,
        "labelIds": ["INBOX", "UNREAD"],
        "snippet": body,
        "internalDate": "1798189200000",
        "payload": {
            "mimeType": "text/plain",
            "headers": [
                { "name": "From", "value": "Sender <sender@example.test>" },
                { "name": "To", "value": "alice@example.test" },
                { "name": "Subject", "value": subject },
                { "name": "Message-ID", "value": format!("<{id}@example.test>") },
                { "name": "Date", "value": "Thu, 24 Dec 2026 10:00:00 +0000" }
            ],
            "body": {
                "size": body.len(),
                "data": URL_SAFE_NO_PAD.encode(body)
            }
        }
    })
}

async fn wait_for_condition<F: Fn() -> bool>(label: &str, max_wait: Duration, check: F) {
    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    panic!("timed out waiting for {label}");
}

#[tokio::test]
async fn gmail_api_live_imap_idle_push_wakeup_triggers_rest_history_without_polling() {
    let http_server = MockServer::start().await;
    let imap_server = MockIdleImapServer::start(MockImapAuthBehavior::AcceptExpectedToken(
        "ya29.live".into(),
    ))
    .await;

    let history_calls = Arc::new(AtomicUsize::new(0));
    let history_calls_bg = Arc::clone(&history_calls);

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [{ "id": "INBOX", "name": "INBOX", "type": "system" }]
        })))
        .mount(&http_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "alice@example.test",
            "historyId": "100"
        })))
        .mount(&http_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [{ "id": "msg-1", "threadId": "thr-1" }]
        })))
        .mount(&http_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/msg-1"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(gmail_full_json(
            "msg-1",
            "thr-1",
            "Initial Mail",
            "Initial body",
        )))
        .mount(&http_server)
        .await;

    struct HistoryResponder {
        calls: Arc<AtomicUsize>,
    }
    impl Respond for HistoryResponder {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            self.calls.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(json!({
                "historyId": "101",
                "history": [{
                    "messagesAdded": [{
                        "message": { "id": "msg-push-2", "threadId": "thr-push-2", "labelIds": ["INBOX", "UNREAD"] }
                    }]
                }]
            }))
        }
    }

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .and(query_param("startHistoryId", "100"))
        .respond_with(HistoryResponder {
            calls: history_calls_bg,
        })
        .mount(&http_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/msg-push-2"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(gmail_full_json(
            "msg-push-2",
            "thr-push-2",
            "Realtime Push Arrived",
            "Delivered by IDLE wake-up",
        )))
        .mount(&http_server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_account(&store, ProviderKind::GoogleApi, "alice@example.test");
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.live".to_string()));
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(http_server.uri())
            .with_http_config(fast_http_config())
            .with_imap_idle(imap_server.idle_config("alice@example.test")),
    )
    .expect("gmail driver");

    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let config = CoordinatorConfig {
        focused_poll_interval: Duration::from_secs(60),
        opportunistic_push_reconcile_interval: Duration::from_secs(600),
        ..CoordinatorConfig::default()
    };
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        config,
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_condition("IMAP IDLE active", Duration::from_secs(3), || {
        handle.push_transport_mode() == PushTransportMode::ImapIdleActive
    })
    .await;

    let cmds = imap_server.commands();
    assert!(
        cmds.iter().any(|c| c.starts_with("EXAMINE INBOX")),
        "expected read-only EXAMINE INBOX, got {cmds:?}"
    );
    assert!(
        !cmds.iter().any(|c| c.starts_with("SELECT ")),
        "opportunistic IDLE must never issue mutable SELECT: {cmds:?}"
    );
    assert_eq!(history_calls.load(Ordering::SeqCst), 0);

    let pushed_at = Instant::now();
    imap_server.emit_exists(2);

    wait_for_condition("push message ingested", Duration::from_millis(500), || {
        active_threads(&store, account.id)
            .iter()
            .any(|t| t.subject == "Realtime Push Arrived")
    })
    .await;

    assert!(
        pushed_at.elapsed() < Duration::from_millis(500),
        "IDLE wake-up took {:?}",
        pushed_at.elapsed()
    );
    assert_eq!(history_calls.load(Ordering::SeqCst), 1);

    while let Ok(ev) = dirty_rx.try_recv() {
        if let DirtyEvent::SyncStatusChanged { state, .. } = ev {
            assert!(
                !matches!(
                    state,
                    SyncState::Error { .. } | SyncState::AuthRequired { .. }
                ),
                "unexpected error state: {state:?}"
            );
        }
    }

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn gmail_api_imap_idle_rejection_and_tcp_refusal_silently_fall_back_to_rest_polling() {
    for use_tcp_refusal in [false, true] {
        let http_server = MockServer::start().await;
        let (idle_cfg, _maybe_imap) = if use_tcp_refusal {
            let dead = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let dead_port = dead.local_addr().expect("addr").port();
            drop(dead);
            let cfg = ImapIdleConfig::new("alice@example.test", "127.0.0.1")
                .with_endpoint("127.0.0.1", dead_port)
                .with_connect_timeout(Duration::from_millis(300));
            (cfg, None)
        } else {
            let imap = MockIdleImapServer::start(MockImapAuthBehavior::RejectNoAlert(
                "IMAP disabled in Gmail settings".to_string(),
            ))
            .await;
            let cfg = imap.idle_config("alice@example.test");
            (cfg, Some(imap))
        };

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/labels"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "labels": [{ "id": "INBOX", "name": "INBOX", "type": "system" }]
            })))
            .mount(&http_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/profile"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "emailAddress": "alice@example.test",
                "historyId": "200"
            })))
            .mount(&http_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "messages": [{ "id": "msg-1", "threadId": "thr-1" }]
            })))
            .mount(&http_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/msg-1"))
            .and(query_param("format", "full"))
            .respond_with(ResponseTemplate::new(200).set_body_json(gmail_full_json(
                "msg-1",
                "thr-1",
                "Initial Mail",
                "Initial body",
            )))
            .mount(&http_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/history"))
            .and(query_param("startHistoryId", "200"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "historyId": "201",
                "history": [{
                    "messagesAdded": [{
                        "message": { "id": "msg-polled-2", "threadId": "thr-polled-2", "labelIds": ["INBOX", "UNREAD"] }
                    }]
                }]
            })))
            .mount(&http_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/msg-polled-2"))
            .and(query_param("format", "full"))
            .respond_with(ResponseTemplate::new(200).set_body_json(gmail_full_json(
                "msg-polled-2",
                "thr-polled-2",
                "Fallback Polled Mail",
                "Delivered via REST history poll",
            )))
            .mount(&http_server)
            .await;

        let (store, _dir) = open_test_store();
        let account = seed_account(&store, ProviderKind::GoogleApi, "alice@example.test");
        let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.only-rest".into()));
        let driver = GmailApiDriver::new(
            token,
            GmailApiConfig::default()
                .with_base_url(http_server.uri())
                .with_http_config(fast_http_config())
                .with_imap_idle(idle_cfg),
        )
        .expect("gmail driver");

        let (dirty_tx, dirty_rx) = async_channel::bounded(256);
        let config = CoordinatorConfig {
            focused_poll_interval: Duration::from_millis(60),
            opportunistic_push_reconcile_interval: Duration::from_secs(600),
            opportunistic_push_retry_cooldown: Duration::from_secs(600),
            ..CoordinatorConfig::default()
        };
        let (handle, join) = AccountCoordinator::spawn_connection(
            account.id,
            CoordinatorConnection {
                driver: Some(Box::new(driver)),
                calendar: None,
                forgets_sync_cursor: false,
            },
            Arc::new(PimStoreMailAdapter::new(store.clone())),
            dirty_tx,
            config,
        );

        handle.sync_now().await.expect("initial sync");
        wait_for_condition(
            "fallback REST poll delivery",
            Duration::from_secs(3),
            || {
                active_threads(&store, account.id)
                    .iter()
                    .any(|t| t.subject == "Fallback Polled Mail")
            },
        )
        .await;

        assert_eq!(
            handle.push_transport_mode(),
            PushTransportMode::PollingFallback
        );

        while let Ok(ev) = dirty_rx.try_recv() {
            if let DirtyEvent::SyncStatusChanged { state, .. } = ev {
                assert!(
                    !matches!(
                        state,
                        SyncState::Error { .. } | SyncState::AuthRequired { .. }
                    ),
                    "opportunistic IMAP failure (tcp_refusal={use_tcp_refusal}) must NEVER surface UI error: {state:?}"
                );
            }
        }

        handle.shutdown().await.expect("shutdown");
        let _ = join.await;
    }
}

#[tokio::test]
async fn microsoft_graph_live_imap_idle_push_wakeup_and_shared_rotated_refresh_token() {
    let http_server = MockServer::start().await;
    let imap_server = MockIdleImapServer::start(MockImapAuthBehavior::AcceptExpectedToken(
        "ms-imap-access-token".into(),
    ))
    .await;

    let base = format!("{}/v1.0", http_server.uri());
    let delta_calls = Arc::new(AtomicUsize::new(0));
    let delta_calls_bg = Arc::clone(&delta_calls);

    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("IMAP.AccessAsUser.All"))
        .and(body_string_contains("refresh_token=ms-refresh-v1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "token_type": "Bearer",
            "expires_in": 3600,
            "access_token": "ms-imap-access-token",
            "refresh_token": "ms-refresh-v2-rotated",
            "scope": "https://outlook.office.com/IMAP.AccessAsUser.All offline_access"
        })))
        .mount(&http_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [{
                "id": "fld-inbox",
                "displayName": "Inbox",
                "wellKnownName": "inbox",
                "childFolderCount": 0,
                "totalItemCount": 1
            }]
        })))
        .mount(&http_server)
        .await;

    struct DeltaResponder {
        calls: Arc<AtomicUsize>,
        base: String,
    }
    impl Respond for DeltaResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let is_delta2 = req.url.query().is_some_and(|q| q.contains("deltatoken=d1"));
            if n == 0 && !is_delta2 {
                ResponseTemplate::new(200).set_body_json(json!({
                    "value": [{
                        "id": "ms-msg-1",
                        "conversationId": "ms-conv-1",
                        "parentFolderId": "fld-inbox",
                        "subject": "Initial Outlook Mail",
                        "isRead": false,
                        "isDraft": false,
                        "receivedDateTime": "2026-12-24T10:00:00Z",
                        "bodyPreview": "Initial body"
                    }],
                    "@odata.deltaLink": format!("{}/me/mailFolders/fld-inbox/messages/delta?deltatoken=d1", self.base)
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "value": [{
                        "id": "ms-msg-2",
                        "conversationId": "ms-conv-2",
                        "parentFolderId": "fld-inbox",
                        "subject": "Outlook IDLE Push Mail",
                        "isRead": false,
                        "isDraft": false,
                        "receivedDateTime": "2026-12-24T10:05:00Z",
                        "bodyPreview": "Woke via Outlook IMAP IDLE"
                    }],
                    "@odata.deltaLink": format!("{}/me/mailFolders/fld-inbox/messages/delta?deltatoken=d2", self.base)
                }))
            }
        }
    }

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders/fld-inbox/messages/delta"))
        .respond_with(DeltaResponder {
            calls: delta_calls_bg,
            base: base.clone(),
        })
        .mount(&http_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/ms-msg-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "ms-msg-1",
            "conversationId": "ms-conv-1",
            "parentFolderId": "fld-inbox",
            "internetMessageId": "<ms-1@contoso.example>",
            "subject": "Initial Outlook Mail",
            "from": {"emailAddress": {"name": "Sender", "address": "sender@contoso.example"}},
            "isRead": false,
            "isDraft": false,
            "receivedDateTime": "2026-12-24T10:00:00Z",
            "bodyPreview": "Initial body",
            "body": {"contentType": "text", "content": "Initial body"},
            "attachments": []
        })))
        .mount(&http_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/ms-msg-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "ms-msg-2",
            "conversationId": "ms-conv-2",
            "parentFolderId": "fld-inbox",
            "internetMessageId": "<ms-2@contoso.example>",
            "subject": "Outlook IDLE Push Mail",
            "from": {"emailAddress": {"name": "Sender", "address": "sender@contoso.example"}},
            "isRead": false,
            "isDraft": false,
            "receivedDateTime": "2026-12-24T10:05:00Z",
            "bodyPreview": "Woke via Outlook IMAP IDLE",
            "body": {"contentType": "text", "content": "Woke via Outlook IMAP IDLE"},
            "attachments": []
        })))
        .mount(&http_server)
        .await;

    let mut oauth_cfg = MicrosoftOAuthClientConfig::new("ms-client-id", None);
    oauth_cfg.token_endpoint = format!("{}/token", http_server.uri());
    oauth_cfg.graph_base_url = base.clone();

    let persisted_snapshots = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let persisted_clone = Arc::clone(&persisted_snapshots);
    let token_source = Arc::new(
        MicrosoftOAuthTokenSource::new(
            oauth_cfg,
            "ms-refresh-v1",
            Some("ms-graph-access-token".to_string()),
            Some(Utc::now() + chrono::Duration::hours(1)),
        )
        .expect("token source")
        .with_scopes(MicrosoftOAuthScopes::MailOnly)
        .with_refresh_callback(Arc::new(move |tokens: &MicrosoftOAuthTokens| {
            persisted_clone.lock().expect("lock").push((
                tokens.refresh_token.to_string(),
                tokens.access_token.to_string(),
            ));
        })),
    );
    let imap_token_source: Arc<dyn BearerTokenProvider> =
        Arc::new(token_source.imap_idle_token_source());

    let (store, _dir) = open_test_store();
    let account = seed_account(&store, ProviderKind::MicrosoftGraph, "alex@contoso.example");
    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(
            &account.primary_email,
            Arc::clone(&token_source) as Arc<dyn BearerTokenProvider>,
        )
        .with_base_url(&base)
        .with_imap_idle(
            imap_server.idle_config(&account.primary_email),
            imap_token_source,
        ),
    )
    .expect("graph driver");

    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let config = CoordinatorConfig {
        focused_poll_interval: Duration::from_secs(60),
        opportunistic_push_reconcile_interval: Duration::from_secs(600),
        ..CoordinatorConfig::default()
    };
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        config,
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_condition("Microsoft IMAP IDLE active", Duration::from_secs(3), || {
        handle.push_transport_mode() == PushTransportMode::ImapIdleActive
    })
    .await;

    // Verify rotated refresh_token was shared atomically with MicrosoftOAuthTokenSource & persisted,
    // while keeping the Graph access_token untouched!
    assert_eq!(
        token_source.current_refresh_token().await.as_str(),
        "ms-refresh-v2-rotated"
    );
    let (cached_graph_token, _) = token_source
        .cached_access_token()
        .await
        .expect("graph access token preserved");
    assert_eq!(cached_graph_token.as_str(), "ms-graph-access-token");
    let snapshots = persisted_snapshots.lock().expect("snapshots").clone();
    assert_eq!(
        snapshots,
        vec![(
            "ms-refresh-v2-rotated".to_string(),
            "ms-graph-access-token".to_string()
        )]
    );

    let pushed_at = Instant::now();
    imap_server.emit_exists(2);

    wait_for_condition(
        "Graph IDLE wake-up synced",
        Duration::from_millis(500),
        || {
            active_threads(&store, account.id)
                .iter()
                .any(|t| t.subject == "Outlook IDLE Push Mail")
        },
    )
    .await;

    assert!(
        pushed_at.elapsed() < Duration::from_millis(500),
        "Outlook IDLE wake-up took {:?}",
        pushed_at.elapsed()
    );
    assert!(delta_calls.load(Ordering::SeqCst) >= 2);

    while let Ok(ev) = dirty_rx.try_recv() {
        if let DirtyEvent::SyncStatusChanged { state, .. } = ev {
            assert!(
                !matches!(
                    state,
                    SyncState::Error { .. } | SyncState::AuthRequired { .. }
                ),
                "unexpected error state: {state:?}"
            );
        }
    }

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn microsoft_graph_imap_token_rejection_silently_falls_back_to_graph_polling() {
    let http_server = MockServer::start().await;
    let imap_server = MockIdleImapServer::start(MockImapAuthBehavior::AcceptExpectedToken(
        "unused-token".into(),
    ))
    .await;
    let base = format!("{}/v1.0", http_server.uri());
    let delta_calls = Arc::new(AtomicUsize::new(0));
    let delta_calls_bg = Arc::clone(&delta_calls);

    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("IMAP.AccessAsUser.All"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": "consent_required",
            "error_description": "AADSTS65001: The user or administrator has not consented to use IMAP.AccessAsUser.All."
        })))
        .expect(1..)
        .mount(&http_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [{
                "id": "fld-inbox",
                "displayName": "Inbox",
                "wellKnownName": "inbox",
                "childFolderCount": 0,
                "totalItemCount": 1
            }]
        })))
        .mount(&http_server)
        .await;

    struct PollDeltaResponder {
        calls: Arc<AtomicUsize>,
        base: String,
    }
    impl Respond for PollDeltaResponder {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(200).set_body_json(json!({
                    "value": [{
                        "id": "ms-1",
                        "conversationId": "conv-1",
                        "parentFolderId": "fld-inbox",
                        "subject": "Initial Graph Mail",
                        "isRead": false,
                        "isDraft": false,
                        "receivedDateTime": "2026-12-24T10:00:00Z",
                        "bodyPreview": "Initial"
                    }],
                    "@odata.deltaLink": format!("{}/me/mailFolders/fld-inbox/messages/delta?deltatoken=d1", self.base)
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "value": [{
                        "id": "ms-2",
                        "conversationId": "conv-2",
                        "parentFolderId": "fld-inbox",
                        "subject": "Graph Delta Poll Mail",
                        "isRead": false,
                        "isDraft": false,
                        "receivedDateTime": "2026-12-24T10:05:00Z",
                        "bodyPreview": "Polled cleanly"
                    }],
                    "@odata.deltaLink": format!("{}/me/mailFolders/fld-inbox/messages/delta?deltatoken=d2", self.base)
                }))
            }
        }
    }

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders/fld-inbox/messages/delta"))
        .respond_with(PollDeltaResponder {
            calls: delta_calls_bg,
            base: base.clone(),
        })
        .mount(&http_server)
        .await;

    for (id, subj) in [
        ("ms-1", "Initial Graph Mail"),
        ("ms-2", "Graph Delta Poll Mail"),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/v1.0/me/messages/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id,
                "conversationId": format!("conv-{id}"),
                "parentFolderId": "fld-inbox",
                "internetMessageId": format!("<{id}@contoso.example>"),
                "subject": subj,
                "from": {"emailAddress": {"name": "Sender", "address": "sender@contoso.example"}},
                "isRead": false,
                "isDraft": false,
                "receivedDateTime": "2026-12-24T10:00:00Z",
                "bodyPreview": subj,
                "body": {"contentType": "text", "content": subj},
                "attachments": []
            })))
            .mount(&http_server)
            .await;
    }

    let mut oauth_cfg = MicrosoftOAuthClientConfig::new("ms-client-id", None);
    oauth_cfg.token_endpoint = format!("{}/token", http_server.uri());
    oauth_cfg.graph_base_url = base.clone();

    let token_source = Arc::new(
        MicrosoftOAuthTokenSource::new(
            oauth_cfg,
            "ms-refresh-stable",
            Some("ms-graph-working-token".to_string()),
            Some(Utc::now() + chrono::Duration::hours(1)),
        )
        .expect("token source"),
    );
    let imap_token_source: Arc<dyn BearerTokenProvider> =
        Arc::new(token_source.imap_idle_token_source());

    let (store, _dir) = open_test_store();
    let account = seed_account(&store, ProviderKind::MicrosoftGraph, "alex@contoso.example");
    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(
            &account.primary_email,
            Arc::clone(&token_source) as Arc<dyn BearerTokenProvider>,
        )
        .with_base_url(&base)
        .with_imap_idle(
            imap_server.idle_config(&account.primary_email),
            imap_token_source,
        ),
    )
    .expect("graph driver");

    let (dirty_tx, dirty_rx) = async_channel::bounded(256);
    let config = CoordinatorConfig {
        focused_poll_interval: Duration::from_millis(60),
        opportunistic_push_reconcile_interval: Duration::from_secs(600),
        ..CoordinatorConfig::default()
    };
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        config,
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_condition("Graph delta poll delivery", Duration::from_secs(3), || {
        active_threads(&store, account.id)
            .iter()
            .any(|t| t.subject == "Graph Delta Poll Mail")
    })
    .await;

    assert_eq!(
        handle.push_transport_mode(),
        PushTransportMode::PollingFallback
    );
    let (graph_tok, _) = token_source
        .cached_access_token()
        .await
        .expect("Graph token must stay intact");
    assert_eq!(graph_tok.as_str(), "ms-graph-working-token");

    while let Ok(ev) = dirty_rx.try_recv() {
        if let DirtyEvent::SyncStatusChanged { state, .. } = ev {
            assert!(
                !matches!(
                    state,
                    SyncState::Error { .. } | SyncState::AuthRequired { .. }
                ),
                "AADSTS65001 on IMAP scope must NEVER surface UI auth/sync error: {state:?}"
            );
        }
    }

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

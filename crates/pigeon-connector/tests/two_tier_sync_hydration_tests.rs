#[allow(dead_code)]
#[path = "support/imap_server.rs"]
mod imap_server;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use chrono::Utc;
use pigeon_connector::PimStoreMailAdapter;
use pigeon_connector::coordinator::{AccountCoordinator, CoordinatorConfig, CoordinatorConnection};
use pigeon_connector::driver::{ConnectorError, RemoteAttachmentRef};
use pigeon_connector::google_api::{GmailApiConfig, GmailApiDriver, GoogleHttpConfig};
use pigeon_connector::google_cal_oauth::BearerTokenProvider;
use pigeon_connector::imap_smtp::{ImapAuth, ImapSmtpConfig, ImapSmtpConnector, ImapTlsMode};
use pigeon_connector::microsoft_graph::{MicrosoftGraphMailConfig, MicrosoftGraphMailDriver};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, BodyCacheState, CalendarCapabilities, InboxFilterMode,
    ProviderCapabilities, ProviderKind, SyncCursor,
};
use pigeon_store::{MemoryCredentialVault, PimStore, StoreConfig, ThreadListQuery};
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use wiremock::matchers::{method, path, query_param};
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

struct CountingJsonResponder {
    count: Arc<AtomicUsize>,
    body: serde_json::Value,
}

impl Respond for CountingJsonResponder {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        self.count.fetch_add(1, Ordering::SeqCst);
        ResponseTemplate::new(200).set_body_json(self.body.clone())
    }
}

struct CountingBytesResponder {
    count: Arc<AtomicUsize>,
    bytes: Vec<u8>,
}

impl Respond for CountingBytesResponder {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        self.count.fetch_add(1, Ordering::SeqCst);
        ResponseTemplate::new(200).set_body_raw(self.bytes.clone(), "application/pdf")
    }
}

#[tokio::test]
async fn gmail_two_tier_sync_lazy_attachments_and_on_demand_hydration() {
    let server = MockServer::start().await;
    let raw_calls = Arc::new(AtomicUsize::new(0));
    let full_calls = Arc::new(AtomicUsize::new(0));
    let metadata_calls = Arc::new(AtomicUsize::new(0));
    let att_calls = Arc::new(AtomicUsize::new(0));
    let pdf_bytes = b"%PDF-1.7\n5MB-simulated-report-payload\n".to_vec();

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [{ "id": "INBOX", "name": "INBOX", "type": "system" }]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "alice@example.test",
            "historyId": "500"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [
                { "id": "msg-1", "threadId": "thr-1" },
                { "id": "msg-2", "threadId": "thr-2" },
                { "id": "msg-3", "threadId": "thr-3" },
                { "id": "msg-4", "threadId": "thr-4" },
                { "id": "msg-5", "threadId": "thr-5" }
            ]
        })))
        .mount(&server)
        .await;

    for idx in 1..=5 {
        let id = format!("msg-{idx}");
        let thr = format!("thr-{idx}");
        let subject = format!("Gmail Subject {idx}");
        let snippet = format!("Snippet for message {idx}");
        let body_text = format!("Full hydrated body text for message {idx}");
        let mut parts = vec![json!({
            "partId": "0",
            "mimeType": "text/plain",
            "body": { "size": body_text.len(), "data": URL_SAFE_NO_PAD.encode(&body_text) }
        })];
        if idx == 1 || idx == 4 {
            parts.push(json!({
                "partId": "1",
                "mimeType": "application/pdf",
                "filename": format!("report-{idx}.pdf"),
                "headers": [
                    { "name": "Content-Disposition", "value": format!("attachment; filename=\"report-{idx}.pdf\"") }
                ],
                "body": {
                    "attachmentId": format!("att-pdf-{idx}"),
                    "size": 5_242_880u64
                }
            }));
        }

        Mock::given(method("GET"))
            .and(path(format!("/gmail/v1/users/me/messages/{id}")))
            .and(query_param("format", "full"))
            .respond_with(CountingJsonResponder {
                count: Arc::clone(&full_calls),
                body: json!({
                    "id": id,
                    "threadId": thr,
                    "labelIds": ["INBOX", "UNREAD"],
                    "snippet": snippet,
                    "internalDate": format!("{}", 1_798_189_200_000i64 - (idx as i64 * 60_000)),
                    "payload": {
                        "mimeType": "multipart/mixed",
                        "headers": [
                            { "name": "From", "value": format!("Sender {idx} <sender{idx}@example.test>") },
                            { "name": "To", "value": "alice@example.test" },
                            { "name": "Subject", "value": subject },
                            { "name": "Message-ID", "value": format!("<{id}@example.test>") },
                            { "name": "Date", "value": "Thu, 24 Dec 2026 10:00:00 +0000" }
                        ],
                        "parts": parts
                    }
                }),
            })
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/gmail/v1/users/me/messages/{id}")))
            .and(query_param("format", "metadata"))
            .respond_with(CountingJsonResponder {
                count: Arc::clone(&metadata_calls),
                body: json!({
                    "id": id,
                    "threadId": thr,
                    "labelIds": ["INBOX", "UNREAD"],
                    "snippet": snippet,
                    "internalDate": format!("{}", 1_798_189_200_000i64 - (idx as i64 * 60_000)),
                    "payload": {
                        "headers": [
                            { "name": "From", "value": format!("Sender {idx} <sender{idx}@example.test>") },
                            { "name": "To", "value": "alice@example.test" },
                            { "name": "Subject", "value": subject },
                            { "name": "Message-ID", "value": format!("<{id}@example.test>") },
                            { "name": "Date", "value": "Thu, 24 Dec 2026 10:00:00 +0000" }
                        ]
                    }
                }),
            })
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/gmail/v1/users/me/messages/{id}")))
            .and(query_param("format", "raw"))
            .respond_with(CountingJsonResponder {
                count: Arc::clone(&raw_calls),
                body: json!({ "id": id }),
            })
            .mount(&server)
            .await;
    }

    Mock::given(method("GET"))
        .and(path(
            "/gmail/v1/users/me/messages/msg-4/attachments/att-pdf-4",
        ))
        .respond_with(CountingJsonResponder {
            count: Arc::clone(&att_calls),
            body: json!({
                "size": pdf_bytes.len(),
                "data": URL_SAFE_NO_PAD.encode(&pdf_bytes)
            }),
        })
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_account(&store, ProviderKind::GoogleApi, "alice@example.test");
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.two-tier".into()));
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(GoogleHttpConfig {
                timeout: Duration::from_secs(5),
                max_retries: 2,
                retry_base_delay: Duration::from_millis(20),
            })
            .with_recent_full_body_count(2),
    )
    .expect("gmail driver");

    let (dirty_tx, _dirty_rx) = async_channel::bounded(128);
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        CoordinatorConfig {
            focused_poll_interval: Duration::from_secs(60),
            ..CoordinatorConfig::default()
        },
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_condition("all 5 Gmail threads synced", Duration::from_secs(3), || {
        active_threads(&store, account.id).len() == 5
    })
    .await;

    // Tier 1 (newest 2): format=full; Tier 2 (older 3): format=metadata; 0 format=raw, 0 attachment downloads.
    assert_eq!(full_calls.load(Ordering::SeqCst), 2);
    assert_eq!(metadata_calls.load(Ordering::SeqCst), 3);
    assert_eq!(raw_calls.load(Ordering::SeqCst), 0);
    assert_eq!(att_calls.load(Ordering::SeqCst), 0);

    let counts = store.storage_diagnostics().expect("counts");
    assert_eq!(counts.total_messages, 5);
    assert_eq!(counts.hydrated_messages, 2);
    assert_eq!(counts.header_only_messages, 3);

    let threads = active_threads(&store, account.id);

    let thr1 = threads
        .iter()
        .find(|t| t.subject == "Gmail Subject 1")
        .expect("thread 1");
    let detail1 = store
        .get_thread_detail(thr1.id)
        .expect("detail1")
        .expect("exists");
    assert_eq!(
        detail1.messages[0].body_cache_state,
        BodyCacheState::BodyCached
    );
    assert_eq!(detail1.attachments.len(), 1);
    assert_eq!(detail1.attachments[0].filename, "report-1.pdf");
    assert_eq!(detail1.attachments[0].byte_size, 5_242_880);
    assert!(!detail1.attachments[0].is_downloaded());

    let thr4 = threads
        .iter()
        .find(|t| t.subject == "Gmail Subject 4")
        .expect("thread 4");
    assert_eq!(thr4.snippet, "Snippet for message 4");
    let detail4_before = store
        .get_thread_detail(thr4.id)
        .expect("detail4")
        .expect("exists");
    assert_eq!(
        detail4_before.messages[0].body_cache_state,
        BodyCacheState::HeadersOnly
    );

    // On-demand hydration of older message 4: fetches format=full once, still 0 attachment downloads!
    let msg4_id = detail4_before.messages[0].id;
    handle
        .hydrate_message(msg4_id)
        .await
        .expect("hydrate msg-4");
    assert_eq!(full_calls.load(Ordering::SeqCst), 3);
    assert_eq!(att_calls.load(Ordering::SeqCst), 0);

    let detail4_after = store
        .get_thread_detail(thr4.id)
        .expect("detail4 after")
        .expect("exists");
    assert_eq!(
        detail4_after.messages[0].body_cache_state,
        BodyCacheState::BodyCached
    );
    assert!(
        detail4_after.messages[0]
            .plain_search_text
            .contains("Full hydrated body text for message 4")
    );
    assert_eq!(detail4_after.attachments.len(), 1);
    let att4 = &detail4_after.attachments[0];
    assert_eq!(att4.filename, "report-4.pdf");
    assert_eq!(att4.byte_size, 5_242_880);
    assert!(!att4.is_downloaded());

    // Explicit attachment download fetches /attachments/att-pdf-4 once and returns exact bytes.
    let downloaded = handle
        .fetch_attachment(
            msg4_id,
            RemoteAttachmentRef {
                part_id: att4.remote_part_id.clone(),
                filename: att4.filename.clone(),
            },
        )
        .await
        .expect("fetch attachment");
    assert_eq!(downloaded, pdf_bytes);
    assert_eq!(att_calls.load(Ordering::SeqCst), 1);
    assert_eq!(raw_calls.load(Ordering::SeqCst), 0);

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn microsoft_graph_two_tier_sync_lazy_attachments_and_on_demand_hydration() {
    let server = MockServer::start().await;
    let base = format!("{}/v1.0", server.uri());
    let full_calls = Arc::new(AtomicUsize::new(0));
    let raw_value_calls = Arc::new(AtomicUsize::new(0));
    let att_value_calls = Arc::new(AtomicUsize::new(0));
    let pdf_bytes = b"%PDF-1.7\nMicrosoft-Graph-5MB-attachment\n".to_vec();

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [{
                "id": "fld-inbox",
                "displayName": "Inbox",
                "wellKnownName": "inbox",
                "childFolderCount": 0,
                "totalItemCount": 5
            }]
        })))
        .mount(&server)
        .await;

    let delta_items: Vec<serde_json::Value> = (1..=5)
        .map(|idx| {
            json!({
                "id": format!("ms-msg-{idx}"),
                "conversationId": format!("ms-conv-{idx}"),
                "parentFolderId": "fld-inbox",
                "internetMessageId": format!("<ms-{idx}@contoso.example>"),
                "subject": format!("Graph Subject {idx}"),
                "from": {"emailAddress": {"name": format!("Sender {idx}"), "address": format!("s{idx}@contoso.example")}},
                "toRecipients": [{"emailAddress": {"name": "Alex", "address": "alex@contoso.example"}}],
                "isRead": false,
                "isDraft": false,
                "hasAttachments": idx == 1 || idx == 4,
                "flag": {"flagStatus": "notFlagged"},
                "receivedDateTime": format!("2026-12-24T10:{:02}:00Z", 50 - idx * 5),
                "bodyPreview": format!("Graph preview {idx}")
            })
        })
        .collect();

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders/fld-inbox/messages/delta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": delta_items,
            "@odata.deltaLink": format!("{base}/me/mailFolders/fld-inbox/messages/delta?deltatoken=d1")
        })))
        .mount(&server)
        .await;

    for idx in 1..=5 {
        let id = format!("ms-msg-{idx}");
        let attachments = if idx == 1 || idx == 4 {
            json!([{
                "id": format!("att-{idx}"),
                "name": format!("deck-{idx}.pdf"),
                "contentType": "application/pdf",
                "size": 5_242_880u64,
                "isInline": false
            }])
        } else {
            json!([])
        };
        Mock::given(method("GET"))
            .and(path(format!("/v1.0/me/messages/{id}")))
            .respond_with(CountingJsonResponder {
                count: Arc::clone(&full_calls),
                body: json!({
                    "id": id,
                    "conversationId": format!("ms-conv-{idx}"),
                    "parentFolderId": "fld-inbox",
                    "internetMessageId": format!("<ms-{idx}@contoso.example>"),
                    "subject": format!("Graph Subject {idx}"),
                    "from": {"emailAddress": {"name": format!("Sender {idx}"), "address": format!("s{idx}@contoso.example")}},
                    "toRecipients": [{"emailAddress": {"name": "Alex", "address": "alex@contoso.example"}}],
                    "isRead": false,
                    "isDraft": false,
                    "hasAttachments": idx == 1 || idx == 4,
                    "flag": {"flagStatus": "notFlagged"},
                    "receivedDateTime": format!("2026-12-24T10:{:02}:00Z", 50 - idx * 5),
                    "bodyPreview": format!("Graph preview {idx}"),
                    "body": {"contentType": "html", "content": format!("<p>Hydrated Graph HTML body {idx}</p>")},
                    "attachments": attachments
                }),
            })
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/v1.0/me/messages/{id}/$value")))
            .respond_with(CountingBytesResponder {
                count: Arc::clone(&raw_value_calls),
                bytes: Vec::new(),
            })
            .mount(&server)
            .await;
    }

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/ms-msg-4/attachments/att-4/$value"))
        .respond_with(CountingBytesResponder {
            count: Arc::clone(&att_value_calls),
            bytes: pdf_bytes.clone(),
        })
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_account(&store, ProviderKind::MicrosoftGraph, "alex@contoso.example");
    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(
            &account.primary_email,
            Arc::new(StaticToken("ms-tok".into())),
        )
        .with_base_url(&base)
        .with_recent_full_body_count(2),
    )
    .expect("graph driver");

    let (dirty_tx, _dirty_rx) = async_channel::bounded(128);
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        CoordinatorConfig {
            focused_poll_interval: Duration::from_secs(60),
            ..CoordinatorConfig::default()
        },
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_condition("all 5 Graph threads synced", Duration::from_secs(3), || {
        active_threads(&store, account.id).len() == 5
    })
    .await;

    // Only newest 2 messages hydrated via $expand=attachments; older 3 came directly from delta JSON;
    // ZERO calls to message /$value or attachment /$value.
    assert_eq!(full_calls.load(Ordering::SeqCst), 2);
    assert_eq!(raw_value_calls.load(Ordering::SeqCst), 0);
    assert_eq!(att_value_calls.load(Ordering::SeqCst), 0);

    let counts = store.storage_diagnostics().expect("counts");
    assert_eq!(counts.total_messages, 5);
    assert_eq!(counts.hydrated_messages, 2);
    assert_eq!(counts.header_only_messages, 3);

    let threads = active_threads(&store, account.id);
    let thr4 = threads
        .iter()
        .find(|t| t.subject == "Graph Subject 4")
        .expect("thread 4");
    assert_eq!(thr4.snippet, "Graph preview 4");
    let detail4_before = store
        .get_thread_detail(thr4.id)
        .expect("detail4")
        .expect("exists");
    assert_eq!(
        detail4_before.messages[0].body_cache_state,
        BodyCacheState::HeadersOnly
    );

    let msg4_id = detail4_before.messages[0].id;
    handle.hydrate_message(msg4_id).await.expect("hydrate msg4");
    assert_eq!(full_calls.load(Ordering::SeqCst), 3);
    assert_eq!(raw_value_calls.load(Ordering::SeqCst), 0);
    assert_eq!(att_value_calls.load(Ordering::SeqCst), 0);

    let detail4_after = store
        .get_thread_detail(thr4.id)
        .expect("detail4 after")
        .expect("exists");
    assert_eq!(
        detail4_after.messages[0].body_cache_state,
        BodyCacheState::BodyCached
    );
    assert!(
        detail4_after.messages[0]
            .plain_search_text
            .contains("Hydrated Graph HTML body 4")
    );
    assert_eq!(detail4_after.attachments.len(), 1);
    let att4 = &detail4_after.attachments[0];
    assert_eq!(att4.filename, "deck-4.pdf");
    assert_eq!(att4.byte_size, 5_242_880);
    assert!(!att4.is_downloaded());

    let downloaded = handle
        .fetch_attachment(
            msg4_id,
            RemoteAttachmentRef {
                part_id: att4.remote_part_id.clone(),
                filename: att4.filename.clone(),
            },
        )
        .await
        .expect("fetch attachment");
    assert_eq!(downloaded, pdf_bytes);
    assert_eq!(att_value_calls.load(Ordering::SeqCst), 1);

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn imap_selective_bodystructure_sync_defers_5mb_attachment_until_download() {
    let (ca_der, acceptor) = imap_server::loopback_tls();
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock IMAP");
    let port = listener.local_addr().expect("addr").port();

    let fetched_commands = Arc::new(Mutex::new(Vec::<String>::new()));
    let fetched_commands_bg = Arc::clone(&fetched_commands);
    let pdf_bytes = b"%PDF-1.7\nIMAP-5MB-attachment-content\n".to_vec();
    let pdf_b64 = BASE64_STANDARD.encode(&pdf_bytes);
    let header_raw = concat!(
        "From: Designer <designer@example.test>\r\n",
        "To: user@example.test\r\n",
        "Subject: Spec With 5MB PDF\r\n",
        "Message-ID: <imap-att-1@example.test>\r\n",
        "Date: Thu, 24 Dec 2026 10:00:00 +0000\r\n",
        "Content-Type: multipart/mixed; boundary=\"b1\"\r\n",
        "\r\n"
    )
    .as_bytes()
    .to_vec();
    let body_part1 = b"Hello from text part 1 only!".to_vec();

    let server_task = tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let cmds = Arc::clone(&fetched_commands_bg);
            let header_raw = header_raw.clone();
            let body_part1 = body_part1.clone();
            let pdf_b64 = pdf_b64.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let (read_half, mut write_half) = tokio::io::split(tls);
                let mut reader = BufReader::new(read_half);
                let _ = write_half
                    .write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] ready\r\n")
                    .await;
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
                    let mut parts = trimmed.splitn(3, ' ');
                    let Some(tag) = parts.next() else { continue };
                    let Some(cmd) = parts.next() else { continue };
                    let rest = parts.next().unwrap_or("");
                    let upper = cmd.to_ascii_uppercase();
                    cmds.lock()
                        .expect("cmds")
                        .push(format!("{upper} {rest}").trim().to_string());

                    match upper.as_str() {
                        "CAPABILITY" => {
                            let _ = write_half
                                .write_all(
                                    format!("* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK done\r\n")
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
                                        "* 1 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 2] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n"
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
                                let bs = "((\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 28 1 NIL NIL NIL NIL)(\"APPLICATION\" \"PDF\" (\"NAME\" \"big-5mb.pdf\") NIL NIL \"BASE64\" 5242880 NIL (\"ATTACHMENT\" (\"FILENAME\" \"big-5mb.pdf\")) NIL NIL) \"MIXED\" (\"BOUNDARY\" \"b1\") NIL NIL NIL)";
                                let prefix = format!(
                                    "* 1 FETCH (UID 1 FLAGS () INTERNALDATE \"24-Dec-2026 10:00:00 +0000\" RFC822.SIZE 5243500 BODYSTRUCTURE {bs} BODY[HEADER] {{{}}}\r\n",
                                    header_raw.len()
                                );
                                let _ = write_half.write_all(prefix.as_bytes()).await;
                                let _ = write_half.write_all(&header_raw).await;
                                let _ = write_half
                                    .write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes())
                                    .await;
                            } else if rest_upper.contains("BODY.PEEK[1]") {
                                let prefix = format!(
                                    "* 1 FETCH (UID 1 FLAGS () INTERNALDATE \"24-Dec-2026 10:00:00 +0000\" BODY[1] {{{}}}\r\n",
                                    body_part1.len()
                                );
                                let _ = write_half.write_all(prefix.as_bytes()).await;
                                let _ = write_half.write_all(&body_part1).await;
                                let _ = write_half
                                    .write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes())
                                    .await;
                            } else if rest_upper.contains("BODY.PEEK[2]") {
                                let prefix = format!(
                                    "* 1 FETCH (UID 1 FLAGS () INTERNALDATE \"24-Dec-2026 10:00:00 +0000\" BODY[2] {{{}}}\r\n",
                                    pdf_b64.len()
                                );
                                let _ = write_half.write_all(prefix.as_bytes()).await;
                                let _ = write_half.write_all(pdf_b64.as_bytes()).await;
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
                        "IDLE" => {
                            let _ = write_half.write_all(b"+ idling\r\n").await;
                            let _ = write_half.flush().await;
                            let mut done = String::new();
                            if matches!(reader.read_line(&mut done).await, Ok(0) | Err(_)) {
                                break;
                            }
                            let _ = write_half
                                .write_all(format!("{tag} OK IDLE done\r\n").as_bytes())
                                .await;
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

    let (store, _dir) = open_test_store();
    let account = seed_account(&store, ProviderKind::ImapSmtpCalDav, "user@example.test");
    let mut cfg = ImapSmtpConfig::standard("user@example.test", "127.0.0.1", "127.0.0.1");
    cfg.imap_port = port;
    cfg.imap_tls = ImapTlsMode::ImplicitTls;
    cfg.server_name_override = Some("localhost".to_string());
    cfg.custom_ca_der = Some(ca_der);
    let driver = ImapSmtpConnector::new(
        cfg,
        ImapAuth::Login {
            username: "user@example.test".to_string(),
            password: Zeroizing::new("secret".to_string()),
        },
    );

    let (dirty_tx, _dirty_rx) = async_channel::bounded(128);
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        CoordinatorConfig {
            focused_poll_interval: Duration::from_secs(60),
            ..CoordinatorConfig::default()
        },
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_condition("IMAP thread synced", Duration::from_secs(3), || {
        active_threads(&store, account.id).len() == 1
    })
    .await;

    let cmds_after_sync = fetched_commands.lock().expect("cmds").clone();
    assert!(
        !cmds_after_sync
            .iter()
            .any(|c| c.to_ascii_uppercase().contains("BODY.PEEK[]")),
        "IMAP selective sync must NOT call BODY.PEEK[] when file attachments exist: {cmds_after_sync:?}"
    );
    assert!(
        !cmds_after_sync
            .iter()
            .any(|c| c.to_ascii_uppercase().contains("BODY.PEEK[2]")),
        "IMAP sync must NOT download attachment section 2: {cmds_after_sync:?}"
    );

    let threads = active_threads(&store, account.id);
    let detail = store
        .get_thread_detail(threads[0].id)
        .expect("detail")
        .expect("exists");
    assert_eq!(
        detail.messages[0].body_cache_state,
        BodyCacheState::BodyCached
    );
    assert!(
        detail.messages[0]
            .plain_search_text
            .contains("Hello from text part 1 only!")
    );
    assert_eq!(detail.attachments.len(), 1);
    let att = &detail.attachments[0];
    assert_eq!(att.filename, "big-5mb.pdf");
    assert_eq!(att.byte_size, 5_242_880);
    assert!(!att.is_downloaded());

    let downloaded = handle
        .fetch_attachment(
            detail.messages[0].id,
            RemoteAttachmentRef {
                part_id: att.remote_part_id.clone(),
                filename: att.filename.clone(),
            },
        )
        .await
        .expect("download IMAP attachment");
    assert_eq!(downloaded, pdf_bytes);

    let cmds_after_download = fetched_commands.lock().expect("cmds").clone();
    assert_eq!(
        cmds_after_download
            .iter()
            .filter(|c| c.to_ascii_uppercase().contains("BODY.PEEK[2]"))
            .count(),
        1
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
    server_task.abort();
}

#[tokio::test]
async fn imap_selective_sync_decodes_korean_charsets_and_encoded_attachment_filenames() {
    let (ca_der, acceptor) = imap_server::loopback_tls();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();

    let mut header_raw = Vec::new();
    header_raw.extend_from_slice(b"From: \"");
    header_raw.extend_from_slice(&[0xC7, 0xD1, 0xB1, 0xDB]);
    header_raw.extend_from_slice(b"\" <korea@example.test>\r\n");
    header_raw.extend_from_slice(b"To: user@example.test\r\n");
    header_raw.extend_from_slice(b"Subject: ");
    header_raw.extend_from_slice(&[0xC7, 0xD1, 0xB1, 0xDB, b' ', 0xBE, 0xC8, 0xB3, 0xE7]);
    header_raw.extend_from_slice(b"\r\n");
    header_raw.extend_from_slice(b"Date: Thu, 24 Dec 2026 10:00:00 +0000\r\n");
    header_raw.extend_from_slice(b"Message-ID: <imap-kr-selective@example.test>\r\n");
    header_raw.extend_from_slice(b"MIME-Version: 1.0\r\n\r\n");

    let mut plain_euc_kr = Vec::new();
    plain_euc_kr.extend_from_slice(&[0xBE, 0xC8, 0xB3, 0xE7]);
    plain_euc_kr.extend_from_slice(b" EUC-KR ");
    plain_euc_kr.extend_from_slice(&[0xC7, 0xD1, 0xB1, 0xDB]);

    let mut html_cp949 = Vec::new();
    html_cp949.extend_from_slice(b"<p>");
    html_cp949.extend_from_slice(&[0x94, 0xEE]);
    html_cp949.extend_from_slice(b" CP949 ");
    html_cp949.extend_from_slice(&[0xBE, 0xC8, 0xB3, 0xE7]);
    html_cp949.extend_from_slice(b"</p>");

    let server_task = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let acceptor = acceptor.clone();
            let header_raw = header_raw.clone();
            let plain_euc_kr = plain_euc_kr.clone();
            let html_cp949 = html_cp949.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let (read_half, mut write_half) = tokio::io::split(tls);
                let mut reader = BufReader::new(read_half);
                let _ = write_half
                    .write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] ready\r\n")
                    .await;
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
                    let mut parts = trimmed.splitn(3, ' ');
                    let Some(tag) = parts.next() else { continue };
                    let Some(cmd) = parts.next() else { continue };
                    let rest = parts.next().unwrap_or("");
                    let upper = cmd.to_ascii_uppercase();

                    match upper.as_str() {
                        "CAPABILITY" => {
                            let _ = write_half
                                .write_all(
                                    format!("* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK done\r\n")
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
                                        "* 1 EXISTS\r\n* OK [UIDVALIDITY 8] ok\r\n* OK [UIDNEXT 2] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n"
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
                                let bs = concat!(
                                    "(",
                                    "(",
                                    "(\"TEXT\" \"PLAIN\" (\"CHARSET\" \"EUC-KR\") NIL NIL \"8BIT\" 16 1 NIL NIL NIL NIL)",
                                    "(\"TEXT\" \"HTML\" (\"CHARSET\" \"CP949\") NIL NIL \"8BIT\" 20 1 NIL NIL NIL NIL)",
                                    " \"ALTERNATIVE\" (\"BOUNDARY\" \"alt1\") NIL NIL NIL)",
                                    "(\"APPLICATION\" \"PDF\" (\"NAME\" \"=?EUC-KR?B?uriw7bytLnBkZg==?=\") NIL NIL \"BASE64\" 1024 NIL (\"ATTACHMENT\" (\"FILENAME\" \"=?EUC-KR?B?uriw7bytLnBkZg==?=\")) NIL NIL)",
                                    "(\"APPLICATION\" \"PDF\" NIL NIL NIL \"BASE64\" 2048 NIL (\"ATTACHMENT\" (\"FILENAME*0*\" \"UTF-8''%EA%B3%84%EC%95\" \"FILENAME*1*\" \"%BD%EC%84%9C.pdf\")) NIL NIL)",
                                    " \"MIXED\" (\"BOUNDARY\" \"mix1\") NIL NIL NIL)"
                                );
                                let prefix = format!(
                                    "* 1 FETCH (UID 1 FLAGS () INTERNALDATE \"24-Dec-2026 10:00:00 +0000\" RFC822.SIZE 4096 BODYSTRUCTURE {bs} BODY[HEADER] {{{}}}\r\n",
                                    header_raw.len()
                                );
                                let _ = write_half.write_all(prefix.as_bytes()).await;
                                let _ = write_half.write_all(&header_raw).await;
                                let _ = write_half
                                    .write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes())
                                    .await;
                            } else if rest_upper.contains("BODY.PEEK[1.1]")
                                && rest_upper.contains("BODY.PEEK[1.2]")
                            {
                                let prefix1 = format!(
                                    "* 1 FETCH (UID 1 FLAGS () INTERNALDATE \"24-Dec-2026 10:00:00 +0000\" BODY[1.1] {{{}}}\r\n",
                                    plain_euc_kr.len()
                                );
                                let _ = write_half.write_all(prefix1.as_bytes()).await;
                                let _ = write_half.write_all(&plain_euc_kr).await;
                                let prefix2 = format!(" BODY[1.2] {{{}}}\r\n", html_cp949.len());
                                let _ = write_half.write_all(prefix2.as_bytes()).await;
                                let _ = write_half.write_all(&html_cp949).await;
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
                        "IDLE" => {
                            let _ = write_half.write_all(b"+ idling\r\n").await;
                            let _ = write_half.flush().await;
                            let mut done = String::new();
                            if matches!(reader.read_line(&mut done).await, Ok(0) | Err(_)) {
                                break;
                            }
                            let _ = write_half
                                .write_all(format!("{tag} OK IDLE done\r\n").as_bytes())
                                .await;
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

    let (store, _dir) = open_test_store();
    let account = seed_account(&store, ProviderKind::ImapSmtpCalDav, "user@example.test");
    let mut cfg = ImapSmtpConfig::standard("user@example.test", "127.0.0.1", "127.0.0.1");
    cfg.imap_port = port;
    cfg.imap_tls = ImapTlsMode::ImplicitTls;
    cfg.server_name_override = Some("localhost".to_string());
    cfg.custom_ca_der = Some(ca_der);
    let driver = ImapSmtpConnector::new(
        cfg,
        ImapAuth::Login {
            username: "user@example.test".to_string(),
            password: Zeroizing::new("secret".to_string()),
        },
    );

    let (dirty_tx, _dirty_rx) = async_channel::bounded(128);
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        CoordinatorConfig {
            focused_poll_interval: Duration::from_secs(60),
            ..CoordinatorConfig::default()
        },
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_condition("Korean IMAP thread synced", Duration::from_secs(3), || {
        active_threads(&store, account.id).len() == 1
    })
    .await;

    let threads = active_threads(&store, account.id);
    let detail = store
        .get_thread_detail(threads[0].id)
        .expect("detail")
        .expect("exists");
    let msg = &detail.messages[0];
    assert_eq!(msg.subject, "한글 안녕");
    assert_eq!(msg.from.len(), 1);
    assert_eq!(msg.from[0].name.as_deref(), Some("한글"));
    assert!(
        msg.plain_search_text.contains("뷁 CP949 안녕"),
        "plain_search_text={}",
        msg.plain_search_text
    );
    assert!(!msg.plain_search_text.contains('\u{FFFD}'));
    let raw_eml = store
        .blobs()
        .read_raw_eml(msg.raw_eml_relpath.as_deref().expect("eml relpath"), None)
        .expect("read raw eml");
    let parsed = pigeon_core::mime::parse_mime_message(&raw_eml).expect("parse synthesized eml");
    assert_eq!(parsed.text_plain.as_deref(), Some("안녕 EUC-KR 한글"));
    assert_eq!(parsed.text_html.as_deref(), Some("<p>뷁 CP949 안녕</p>"));

    let filenames: Vec<&str> = detail
        .attachments
        .iter()
        .map(|att| att.filename.as_str())
        .collect();
    assert_eq!(filenames, vec!["보고서.pdf", "계약서.pdf"]);
    assert!(detail.attachments.iter().all(|att| !att.is_downloaded()));

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
    server_task.abort();
}

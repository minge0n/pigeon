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
    Account, AccountId, AccountSettings, AttachmentId, AttachmentMeta, BodyCacheState,
    CalendarCapabilities, Collection, CollectionId, CollectionKind, DirtyEvent, EmailAddress,
    FolderPath, InboxFilterMode, ItipMethod, Message, MessageId, ProviderCapabilities,
    ProviderKind, SyncCursor, SyncState, SystemRole, ThreadId,
};
use pigeon_store::{
    IngestMessage, MailSyncBatch, MemoryCredentialVault, PimStore, StoreConfig, ThreadListQuery,
};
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

const GRAPH_MESSAGE_BASE_SELECT_PROPERTIES: &[&str] = &[
    "id",
    "conversationId",
    "internetMessageId",
    "internetMessageHeaders",
    "subject",
    "from",
    "sender",
    "toRecipients",
    "ccRecipients",
    "replyTo",
    "receivedDateTime",
    "sentDateTime",
    "parentFolderId",
    "body",
    "bodyPreview",
    "isRead",
    "isDraft",
    "hasAttachments",
    "flag",
];

const GRAPH_ATTACHMENT_BASE_SELECT_PROPERTIES: &[&str] = &[
    "id",
    "name",
    "contentType",
    "size",
    "isInline",
    "lastModifiedDateTime",
];

fn parse_expand_attachments_select(expand_raw: &str) -> Option<&str> {
    let inner = expand_raw
        .trim()
        .strip_prefix("attachments(")?
        .strip_suffix(')')?;
    inner
        .split(';')
        .map(str::trim)
        .find_map(|clause| clause.strip_prefix("$select="))
}

struct GraphSelectValidatingResponder {
    ok_count: Option<Arc<AtomicUsize>>,
    bad_request_count: Option<Arc<AtomicUsize>>,
    allow_event_message_cast: bool,
    allow_file_attachment_cast: bool,
    empty_400_body: bool,
    body: serde_json::Value,
}

impl GraphSelectValidatingResponder {
    fn reject_property(&self, field: &str, odata_type: &str) -> ResponseTemplate {
        if let Some(bad) = &self.bad_request_count {
            bad.fetch_add(1, Ordering::SeqCst);
        }
        if self.empty_400_body {
            return ResponseTemplate::new(400);
        }
        ResponseTemplate::new(400).set_body_json(json!({
            "error": {
                "code": "BadRequest",
                "message": format!(
                    "Could not find a property named '{field}' on type '{odata_type}'."
                )
            }
        }))
    }
}

impl Respond for GraphSelectValidatingResponder {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        if let Some((_, select_raw)) = req.url.query_pairs().find(|(k, _)| k == "$select") {
            for field in select_raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let is_base = GRAPH_MESSAGE_BASE_SELECT_PROPERTIES.contains(&field);
                let is_allowed_cast = self.allow_event_message_cast
                    && field == "microsoft.graph.eventMessage/meetingMessageType";
                if !is_base && !is_allowed_cast {
                    return self.reject_property(field, "microsoft.graph.message");
                }
            }
        }
        if let Some((_, expand_raw)) = req.url.query_pairs().find(|(k, _)| k == "$expand")
            && expand_raw.trim().starts_with("attachments(")
        {
            let Some(att_select_raw) = parse_expand_attachments_select(&expand_raw) else {
                return self.reject_property(&expand_raw, "microsoft.graph.attachment");
            };
            for field in att_select_raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let is_base = GRAPH_ATTACHMENT_BASE_SELECT_PROPERTIES.contains(&field);
                let is_allowed_cast = self.allow_file_attachment_cast
                    && field == "microsoft.graph.fileAttachment/contentId";
                if !is_base && !is_allowed_cast {
                    return self.reject_property(field, "microsoft.graph.attachment");
                }
            }
        }
        if let Some(ok) = &self.ok_count {
            ok.fetch_add(1, Ordering::SeqCst);
        }
        ResponseTemplate::new(200).set_body_json(self.body.clone())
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
        .respond_with(GraphSelectValidatingResponder {
            ok_count: None,
            bad_request_count: None,
            allow_event_message_cast: true,
            allow_file_attachment_cast: true,
            empty_400_body: false,
            body: json!({
                "value": delta_items,
                "@odata.deltaLink": format!("{base}/me/mailFolders/fld-inbox/messages/delta?deltatoken=d1")
            }),
        })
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
            .respond_with(GraphSelectValidatingResponder {
                ok_count: Some(Arc::clone(&full_calls)),
                bad_request_count: None,
                allow_event_message_cast: true,
                allow_file_attachment_cast: true,
                empty_400_body: false,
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

fn sample_invite_ics(uid: &str, summary: &str, organizer: &str, attendee: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\n\
         VERSION:2.0\r\n\
         PRODID:-//Pigeon Test//EN\r\n\
         METHOD:REQUEST\r\n\
         BEGIN:VEVENT\r\n\
         UID:{uid}\r\n\
         SEQUENCE:0\r\n\
         DTSTAMP:20261229T130000Z\r\n\
         DTSTART:20270110T010000Z\r\n\
         DTEND:20270110T020000Z\r\n\
         SUMMARY:{summary}\r\n\
         ORGANIZER:mailto:{organizer}\r\n\
         ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:{attendee}\r\n\
         END:VEVENT\r\n\
         END:VCALENDAR\r\n"
    )
}

#[tokio::test]
async fn gmail_format_full_fetches_offloaded_calendar_parts_and_deduplicates() {
    let server = MockServer::start().await;
    let ics = sample_invite_ics(
        "tips-invite@google.com",
        "[TIPS] 연구비 집행 후 처리",
        "organizer@algorix.io",
        "mingeon.kim@algorix.io",
    );
    let ics_b64 = URL_SAFE_NO_PAD.encode(ics.as_bytes());
    let alt_att_calls = Arc::new(AtomicUsize::new(0));
    let file_att_calls = Arc::new(AtomicUsize::new(0));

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
            "emailAddress": "mingeon.kim@algorix.io",
            "historyId": "700"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [
                { "id": "msg-cal-1", "threadId": "thr-cal-1" },
                { "id": "msg-cal-2", "threadId": "thr-cal-2" }
            ]
        })))
        .mount(&server)
        .await;

    for idx in 1..=2 {
        let id = format!("msg-cal-{idx}");
        let thr = format!("thr-cal-{idx}");
        let subject = format!("Invitation: [TIPS] 연구비 집행 후 처리 #{idx}");
        let plain = "You have been invited to the TIPS follow-up meeting.";
        let html = "<p>You have been invited to the TIPS follow-up meeting.</p>";
        let alt_att_id = format!("att-cal-alt-{idx}");
        let file_att_id = format!("att-cal-file-{idx}");

        Mock::given(method("GET"))
            .and(path(format!("/gmail/v1/users/me/messages/{id}")))
            .and(query_param("format", "full"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id,
                "threadId": thr,
                "labelIds": ["INBOX", "UNREAD"],
                "snippet": plain,
                "internalDate": format!("{}", 1_798_550_000_000i64 - (idx as i64 * 60_000)),
                "payload": {
                    "mimeType": "multipart/mixed",
                    "headers": [
                        { "name": "From", "value": "Organizer <organizer@algorix.io>" },
                        { "name": "To", "value": "mingeon.kim@algorix.io" },
                        { "name": "Subject", "value": subject },
                        { "name": "Message-ID", "value": format!("<{id}@algorix.io>") },
                        { "name": "Date", "value": "Tue, 29 Dec 2026 13:14:05 +0000" }
                    ],
                    "parts": [
                        {
                            "partId": "0",
                            "mimeType": "multipart/alternative",
                            "parts": [
                                {
                                    "partId": "0.0",
                                    "mimeType": "text/plain",
                                    "body": { "size": plain.len(), "data": URL_SAFE_NO_PAD.encode(plain) }
                                },
                                {
                                    "partId": "0.1",
                                    "mimeType": "text/html",
                                    "body": { "size": html.len(), "data": URL_SAFE_NO_PAD.encode(html) }
                                },
                                {
                                    "partId": "0.2",
                                    "mimeType": "text/calendar",
                                    "filename": "",
                                    "headers": [
                                        { "name": "Content-Type", "value": "text/calendar; charset=\"UTF-8\"; method=REQUEST" }
                                    ],
                                    "body": { "attachmentId": alt_att_id, "size": ics.len() }
                                }
                            ]
                        },
                        {
                            "partId": "1",
                            "mimeType": "application/ics",
                            "filename": "invite.ics",
                            "headers": [
                                { "name": "Content-Type", "value": "application/ics; name=\"invite.ics\"" },
                                { "name": "Content-Disposition", "value": "attachment; filename=\"invite.ics\"" }
                            ],
                            "body": { "attachmentId": file_att_id, "size": ics.len() }
                        }
                    ]
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/gmail/v1/users/me/messages/{id}")))
            .and(query_param("format", "metadata"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id,
                "threadId": thr,
                "labelIds": ["INBOX", "UNREAD"],
                "snippet": plain,
                "internalDate": format!("{}", 1_798_550_000_000i64 - (idx as i64 * 60_000)),
                "payload": {
                    "headers": [
                        { "name": "From", "value": "Organizer <organizer@algorix.io>" },
                        { "name": "To", "value": "mingeon.kim@algorix.io" },
                        { "name": "Subject", "value": subject },
                        { "name": "Message-ID", "value": format!("<{id}@algorix.io>") },
                        { "name": "Date", "value": "Tue, 29 Dec 2026 13:14:05 +0000" }
                    ]
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(format!(
                "/gmail/v1/users/me/messages/{id}/attachments/{alt_att_id}"
            )))
            .respond_with(CountingJsonResponder {
                count: Arc::clone(&alt_att_calls),
                body: json!({ "size": ics.len(), "data": ics_b64 }),
            })
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(format!(
                "/gmail/v1/users/me/messages/{id}/attachments/{file_att_id}"
            )))
            .respond_with(CountingJsonResponder {
                count: Arc::clone(&file_att_calls),
                body: json!({ "size": ics.len(), "data": ics_b64 }),
            })
            .mount(&server)
            .await;
    }

    let (store, _dir) = open_test_store();
    let account = seed_account(&store, ProviderKind::GoogleApi, "mingeon.kim@algorix.io");
    let gmail_cfg = GmailApiConfig::default()
        .with_base_url(server.uri())
        .with_http_config(GoogleHttpConfig {
            timeout: Duration::from_secs(5),
            max_retries: 1,
            retry_base_delay: Duration::from_millis(20),
        })
        .with_recent_full_body_count(1);
    let driver =
        GmailApiDriver::new(Arc::new(StaticToken("tok".into())), gmail_cfg).expect("gmail driver");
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
    wait_for_condition(
        "both Gmail calendar threads synced",
        Duration::from_secs(3),
        || active_threads(&store, account.id).len() == 2,
    )
    .await;

    let threads = active_threads(&store, account.id);
    let thr1 = threads
        .iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("thr-cal-1"))
        .expect("thr-cal-1");
    let thr2 = threads
        .iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("thr-cal-2"))
        .expect("thr-cal-2");

    let detail2_before = store
        .get_thread_detail(thr2.id)
        .expect("detail2")
        .expect("exists");
    assert_eq!(
        detail2_before.messages[0].body_cache_state,
        BodyCacheState::HeadersOnly
    );
    handle
        .hydrate_message(detail2_before.messages[0].id)
        .await
        .expect("hydrate msg-cal-2");

    for tid in [thr1.id, thr2.id] {
        let summary = store
            .get_thread_summary(tid)
            .expect("summary")
            .expect("exists");
        assert!(
            summary.has_calendar_invite,
            "thread must flag calendar invite"
        );
        assert!(
            summary.has_attachments,
            "invite.ics keeps 0.2.2 has_attachments"
        );

        let detail = store
            .get_thread_detail(tid)
            .expect("detail")
            .expect("exists");
        assert_eq!(
            detail.invite_links.len(),
            1,
            "duplicate ICS parts must deduplicate"
        );
        assert_eq!(detail.invite_links[0].itip_method, ItipMethod::Request);
        assert_eq!(detail.invite_links[0].ical_uid, "tips-invite@google.com");
        assert_eq!(
            detail.invite_links[0].snapshot_summary,
            "[TIPS] 연구비 집행 후 처리"
        );
        assert_eq!(detail.attachments.len(), 1);
        assert_eq!(detail.attachments[0].filename, "invite.ics");
        assert!(detail.attachments[0].is_calendar_invite);
        assert!(!detail.attachments[0].is_inline);

        let msg = &detail.messages[0];
        let raw_eml = store
            .blobs()
            .read_raw_eml(msg.raw_eml_relpath.as_deref().expect("eml"), None)
            .expect("read eml");
        let raw_str = String::from_utf8_lossy(&raw_eml);
        assert!(
            raw_str.contains("Content-Type: text/calendar; charset=UTF-8; method=REQUEST"),
            "synthetic MIME must preserve method=REQUEST: {raw_str}"
        );
        let parsed = pigeon_core::mime::parse_mime_message(&raw_eml).expect("parse eml");
        assert_eq!(parsed.calendar_parts.len(), 1);
        assert_eq!(parsed.calendar_parts[0].method, Some(ItipMethod::Request));

        let ast = store
            .blobs()
            .read_email_ast(msg.sanitized_html_relpath.as_deref().expect("ast"))
            .expect("read ast");
        let banner = ast.calendar_banner.expect("calendar banner in EmailAst");
        assert_eq!(banner.method, ItipMethod::Request);
        assert_eq!(banner.summary, "[TIPS] 연구비 집행 후 처리");
    }

    assert_eq!(alt_att_calls.load(Ordering::SeqCst), 2);
    assert_eq!(file_att_calls.load(Ordering::SeqCst), 2);

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn microsoft_graph_hydrates_ics_attachment_and_meeting_message_raw_mime() {
    let server = MockServer::start().await;
    let base = format!("{}/v1.0", server.uri());
    let att_ics_calls = Arc::new(AtomicUsize::new(0));
    let raw_meeting_calls = Arc::new(AtomicUsize::new(0));
    let raw_base_event_calls = Arc::new(AtomicUsize::new(0));
    let att_tentative_calls = Arc::new(AtomicUsize::new(0));

    let ics_attached = sample_invite_ics(
        "graph-ics-1@contoso.test",
        "Quarterly Architecture Review",
        "pm@contoso.test",
        "alex@contoso.test",
    );
    let ics_meeting = sample_invite_ics(
        "graph-meeting-1@contoso.test",
        "Teams Standup",
        "lead@contoso.test",
        "alex@contoso.test",
    );
    let ics_base_event = sample_invite_ics(
        "graph-base-event-1@contoso.test",
        "Design Sync",
        "design@contoso.test",
        "alex@contoso.test",
    );
    let ics_tentative_no_method = concat!(
        "BEGIN:VCALENDAR\r\n",
        "VERSION:2.0\r\n",
        "PRODID:-//Contoso//Graph//EN\r\n",
        "BEGIN:VEVENT\r\n",
        "UID:graph-tentative-1@contoso.test\r\n",
        "DTSTAMP:20261229T133000Z\r\n",
        "DTSTART:20270107T020000Z\r\n",
        "DTEND:20270107T030000Z\r\n",
        "SUMMARY:Tentative Sync\r\n",
        "ORGANIZER:mailto:lead@contoso.test\r\n",
        "ATTENDEE;PARTSTAT=TENTATIVE:mailto:alex@contoso.test\r\n",
        "END:VEVENT\r\n",
        "END:VCALENDAR\r\n"
    );
    let raw_meeting_mime = format!(
        "From: Lead <lead@contoso.test>\r\n\
         To: alex@contoso.test\r\n\
         Subject: Teams Standup\r\n\
         Message-ID: <ms-meeting-1@contoso.test>\r\n\
         Date: Tue, 29 Dec 2026 13:20:00 +0000\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/alternative; boundary=\"ms-cal-bnd\"\r\n\r\n\
         --ms-cal-bnd\r\n\
         Content-Type: text/plain; charset=UTF-8\r\n\r\n\
         Join Teams Standup\r\n\
         --ms-cal-bnd\r\n\
         Content-Type: text/calendar; charset=UTF-8; method=REQUEST\r\n\r\n\
         {ics_meeting}\r\n\
         --ms-cal-bnd--\r\n"
    );
    let raw_base_event_mime = format!(
        "From: Design <design@contoso.test>\r\n\
         To: alex@contoso.test\r\n\
         Subject: Design Sync\r\n\
         Message-ID: <ms-base-event-1@contoso.test>\r\n\
         Date: Tue, 29 Dec 2026 13:25:00 +0000\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/alternative; boundary=\"ms-base-bnd\"\r\n\r\n\
         --ms-base-bnd\r\n\
         Content-Type: text/plain; charset=UTF-8\r\n\r\n\
         Join Design Sync\r\n\
         --ms-base-bnd\r\n\
         Content-Type: text/calendar; charset=UTF-8; method=REQUEST\r\n\r\n\
         {ics_base_event}\r\n\
         --ms-base-bnd--\r\n"
    );

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [{
                "id": "fld-inbox",
                "displayName": "Inbox",
                "wellKnownName": "inbox",
                "childFolderCount": 0,
                "totalItemCount": 4
            }]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders/fld-inbox/messages/delta"))
        .respond_with(GraphSelectValidatingResponder {
            ok_count: None,
            bad_request_count: None,
            allow_event_message_cast: true,
            allow_file_attachment_cast: true,
            empty_400_body: false,
            body: json!({
                "value": [
                    {
                        "id": "ms-msg-ics",
                        "conversationId": "ms-conv-ics",
                        "parentFolderId": "fld-inbox",
                        "internetMessageId": "<ms-ics-1@contoso.test>",
                        "subject": "Quarterly Architecture Review",
                        "from": {"emailAddress": {"name": "PM", "address": "pm@contoso.test"}},
                        "toRecipients": [{"emailAddress": {"name": "Alex", "address": "alex@contoso.test"}}],
                        "isRead": false,
                        "isDraft": false,
                        "hasAttachments": true,
                        "flag": {"flagStatus": "notFlagged"},
                        "receivedDateTime": "2026-12-29T13:15:00Z",
                        "bodyPreview": "Attached invite"
                    },
                    {
                        "id": "ms-msg-meeting",
                        "conversationId": "ms-conv-meeting",
                        "parentFolderId": "fld-inbox",
                        "internetMessageId": "<ms-meeting-1@contoso.test>",
                        "subject": "Teams Standup",
                        "from": {"emailAddress": {"name": "Lead", "address": "lead@contoso.test"}},
                        "toRecipients": [{"emailAddress": {"name": "Alex", "address": "alex@contoso.test"}}],
                        "isRead": false,
                        "isDraft": false,
                        "hasAttachments": false,
                        "flag": {"flagStatus": "notFlagged"},
                        "receivedDateTime": "2026-12-29T13:20:00Z",
                        "bodyPreview": "Join Teams Standup"
                    },
                    {
                        "id": "ms-msg-base-event",
                        "conversationId": "ms-conv-base-event",
                        "parentFolderId": "fld-inbox",
                        "internetMessageId": "<ms-base-event-1@contoso.test>",
                        "subject": "Design Sync",
                        "from": {"emailAddress": {"name": "Design", "address": "design@contoso.test"}},
                        "toRecipients": [{"emailAddress": {"name": "Alex", "address": "alex@contoso.test"}}],
                        "isRead": false,
                        "isDraft": false,
                        "hasAttachments": false,
                        "flag": {"flagStatus": "notFlagged"},
                        "receivedDateTime": "2026-12-29T13:25:00Z",
                        "bodyPreview": "Join Design Sync"
                    },
                    {
                        "id": "ms-msg-tentative",
                        "conversationId": "ms-conv-tentative",
                        "parentFolderId": "fld-inbox",
                        "internetMessageId": "<ms-tentative-1@contoso.test>",
                        "subject": "Tentative: Tentative Sync",
                        "from": {"emailAddress": {"name": "Lead", "address": "lead@contoso.test"}},
                        "toRecipients": [{"emailAddress": {"name": "Alex", "address": "alex@contoso.test"}}],
                        "isRead": false,
                        "isDraft": false,
                        "hasAttachments": true,
                        "flag": {"flagStatus": "notFlagged"},
                        "receivedDateTime": "2026-12-29T13:30:00Z",
                        "bodyPreview": "Tentatively accepted"
                    }
                ],
                "@odata.deltaLink": format!("{base}/me/mailFolders/fld-inbox/messages/delta?deltatoken=d2")
            }),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/ms-msg-ics"))
        .respond_with(GraphSelectValidatingResponder {
            ok_count: None,
            bad_request_count: None,
            allow_event_message_cast: true,
            allow_file_attachment_cast: true,
            empty_400_body: false,
            body: json!({
                "id": "ms-msg-ics",
                "conversationId": "ms-conv-ics",
                "parentFolderId": "fld-inbox",
                "internetMessageId": "<ms-ics-1@contoso.test>",
                "subject": "Quarterly Architecture Review",
                "from": {"emailAddress": {"name": "PM", "address": "pm@contoso.test"}},
                "toRecipients": [{"emailAddress": {"name": "Alex", "address": "alex@contoso.test"}}],
                "isRead": false,
                "isDraft": false,
                "hasAttachments": true,
                "flag": {"flagStatus": "notFlagged"},
                "receivedDateTime": "2026-12-29T13:15:00Z",
                "bodyPreview": "Attached invite",
                "body": {"contentType": "html", "content": "<p>See invite.ics attached.</p>"},
                "attachments": [{
                    "id": "att-ics",
                    "name": "invite.ics",
                    "contentType": "text/calendar; method=REQUEST",
                    "size": ics_attached.len(),
                    "isInline": false
                }]
            }),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(
            "/v1.0/me/messages/ms-msg-ics/attachments/att-ics/$value",
        ))
        .respond_with(CountingBytesResponder {
            count: Arc::clone(&att_ics_calls),
            bytes: ics_attached.as_bytes().to_vec(),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/ms-msg-meeting"))
        .respond_with(GraphSelectValidatingResponder {
            ok_count: None,
            bad_request_count: None,
            allow_event_message_cast: true,
            allow_file_attachment_cast: true,
            empty_400_body: false,
            body: json!({
                "@odata.type": "#microsoft.graph.eventMessageRequest",
                "id": "ms-msg-meeting",
                "conversationId": "ms-conv-meeting",
                "parentFolderId": "fld-inbox",
                "internetMessageId": "<ms-meeting-1@contoso.test>",
                "subject": "Teams Standup",
                "from": {"emailAddress": {"name": "Lead", "address": "lead@contoso.test"}},
                "toRecipients": [{"emailAddress": {"name": "Alex", "address": "alex@contoso.test"}}],
                "isRead": false,
                "isDraft": false,
                "hasAttachments": false,
                "flag": {"flagStatus": "notFlagged"},
                "meetingMessageType": "meetingRequest",
                "receivedDateTime": "2026-12-29T13:20:00Z",
                "bodyPreview": "Join Teams Standup",
                "body": {"contentType": "html", "content": "<p>Join Teams Standup</p>"},
                "attachments": []
            }),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/ms-msg-meeting/$value"))
        .respond_with(CountingBytesResponder {
            count: Arc::clone(&raw_meeting_calls),
            bytes: raw_meeting_mime.into_bytes(),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/ms-msg-base-event"))
        .respond_with(GraphSelectValidatingResponder {
            ok_count: None,
            bad_request_count: None,
            allow_event_message_cast: true,
            allow_file_attachment_cast: true,
            empty_400_body: false,
            body: json!({
                "@odata.type": "#microsoft.graph.eventMessage",
                "id": "ms-msg-base-event",
                "conversationId": "ms-conv-base-event",
                "parentFolderId": "fld-inbox",
                "internetMessageId": "<ms-base-event-1@contoso.test>",
                "subject": "Design Sync",
                "from": {"emailAddress": {"name": "Design", "address": "design@contoso.test"}},
                "toRecipients": [{"emailAddress": {"name": "Alex", "address": "alex@contoso.test"}}],
                "isRead": false,
                "isDraft": false,
                "hasAttachments": false,
                "flag": {"flagStatus": "notFlagged"},
                "receivedDateTime": "2026-12-29T13:25:00Z",
                "bodyPreview": "Join Design Sync",
                "body": {"contentType": "html", "content": "<p>Join Design Sync</p>"},
                "attachments": []
            }),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/ms-msg-base-event/$value"))
        .respond_with(CountingBytesResponder {
            count: Arc::clone(&raw_base_event_calls),
            bytes: raw_base_event_mime.into_bytes(),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/ms-msg-tentative"))
        .respond_with(GraphSelectValidatingResponder {
            ok_count: None,
            bad_request_count: None,
            allow_event_message_cast: true,
            allow_file_attachment_cast: true,
            empty_400_body: false,
            body: json!({
                "@odata.type": "#microsoft.graph.eventMessageResponse",
                "id": "ms-msg-tentative",
                "conversationId": "ms-conv-tentative",
                "parentFolderId": "fld-inbox",
                "internetMessageId": "<ms-tentative-1@contoso.test>",
                "subject": "Tentative: Tentative Sync",
                "from": {"emailAddress": {"name": "Lead", "address": "lead@contoso.test"}},
                "toRecipients": [{"emailAddress": {"name": "Alex", "address": "alex@contoso.test"}}],
                "isRead": false,
                "isDraft": false,
                "hasAttachments": true,
                "flag": {"flagStatus": "notFlagged"},
                "meetingMessageType": "meetingTenativelyAccepted",
                "receivedDateTime": "2026-12-29T13:30:00Z",
                "bodyPreview": "Tentatively accepted",
                "body": {"contentType": "html", "content": "<p>Tentatively accepted</p>"},
                "attachments": [{
                    "id": "att-tentative",
                    "name": "reply.ics",
                    "contentType": "text/calendar",
                    "size": ics_tentative_no_method.len(),
                    "isInline": false
                }]
            }),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(
            "/v1.0/me/messages/ms-msg-tentative/attachments/att-tentative/$value",
        ))
        .respond_with(CountingBytesResponder {
            count: Arc::clone(&att_tentative_calls),
            bytes: ics_tentative_no_method.as_bytes().to_vec(),
        })
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_account(&store, ProviderKind::MicrosoftGraph, "alex@contoso.test");
    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(
            &account.primary_email,
            Arc::new(StaticToken("ms-tok".into())),
        )
        .with_base_url(&base)
        .with_recent_full_body_count(10),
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
    wait_for_condition(
        "all 4 Graph invite threads synced",
        Duration::from_secs(3),
        || active_threads(&store, account.id).len() == 4,
    )
    .await;

    let threads = active_threads(&store, account.id);
    let ics_thr = threads
        .iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("ms-conv-ics"))
        .expect("ms-conv-ics");
    assert!(ics_thr.has_calendar_invite);
    assert!(ics_thr.has_attachments);
    let ics_detail = store
        .get_thread_detail(ics_thr.id)
        .expect("ics detail")
        .expect("exists");
    assert_eq!(ics_detail.invite_links.len(), 1);
    assert_eq!(ics_detail.invite_links[0].itip_method, ItipMethod::Request);
    assert_eq!(
        ics_detail.invite_links[0].ical_uid,
        "graph-ics-1@contoso.test"
    );
    let ics_ast = store
        .blobs()
        .read_email_ast(
            ics_detail.messages[0]
                .sanitized_html_relpath
                .as_deref()
                .expect("ast"),
        )
        .expect("read ics ast");
    assert_eq!(
        ics_ast.calendar_banner.as_ref().map(|b| b.summary.as_str()),
        Some("Quarterly Architecture Review")
    );

    let meeting_thr = threads
        .iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("ms-conv-meeting"))
        .expect("ms-conv-meeting");
    assert!(meeting_thr.has_calendar_invite);
    let meeting_detail = store
        .get_thread_detail(meeting_thr.id)
        .expect("meeting detail")
        .expect("exists");
    assert_eq!(meeting_detail.invite_links.len(), 1);
    assert_eq!(
        meeting_detail.invite_links[0].itip_method,
        ItipMethod::Request
    );
    assert_eq!(
        meeting_detail.invite_links[0].ical_uid,
        "graph-meeting-1@contoso.test"
    );
    let meeting_ast = store
        .blobs()
        .read_email_ast(
            meeting_detail.messages[0]
                .sanitized_html_relpath
                .as_deref()
                .expect("ast"),
        )
        .expect("read meeting ast");
    assert_eq!(
        meeting_ast
            .calendar_banner
            .as_ref()
            .map(|b| b.summary.as_str()),
        Some("Teams Standup")
    );

    let base_event_thr = threads
        .iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("ms-conv-base-event"))
        .expect("ms-conv-base-event");
    assert!(base_event_thr.has_calendar_invite);
    let base_event_detail = store
        .get_thread_detail(base_event_thr.id)
        .expect("base event detail")
        .expect("exists");
    assert_eq!(base_event_detail.invite_links.len(), 1);
    assert_eq!(
        base_event_detail.invite_links[0].ical_uid,
        "graph-base-event-1@contoso.test"
    );

    let tentative_thr = threads
        .iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("ms-conv-tentative"))
        .expect("ms-conv-tentative");
    assert!(tentative_thr.has_calendar_invite);
    let tentative_detail = store
        .get_thread_detail(tentative_thr.id)
        .expect("tentative detail")
        .expect("exists");
    assert_eq!(tentative_detail.invite_links.len(), 1);
    assert_eq!(
        tentative_detail.invite_links[0].itip_method,
        ItipMethod::Reply
    );
    assert_eq!(
        tentative_detail.invite_links[0].ical_uid,
        "graph-tentative-1@contoso.test"
    );

    assert_eq!(att_ics_calls.load(Ordering::SeqCst), 1);
    assert_eq!(raw_meeting_calls.load(Ordering::SeqCst), 1);
    assert_eq!(raw_base_event_calls.load(Ordering::SeqCst), 1);
    assert_eq!(att_tentative_calls.load(Ordering::SeqCst), 1);

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn microsoft_graph_falls_back_to_base_select_when_event_message_cast_returns_400() {
    let server = MockServer::start().await;
    let base = format!("{}/v1.0", server.uri());
    let cast_bad_request_calls = Arc::new(AtomicUsize::new(0));
    let base_select_ok_calls = Arc::new(AtomicUsize::new(0));
    let raw_meeting_calls = Arc::new(AtomicUsize::new(0));

    let ics_meeting = sample_invite_ics(
        "graph-fallback-meeting@contoso.test",
        "Hybrid Fallback Sync",
        "lead@contoso.test",
        "alex@contoso.test",
    );
    let raw_meeting_mime = format!(
        "From: Lead <lead@contoso.test>\r\n\
         To: alex@contoso.test\r\n\
         Subject: Hybrid Fallback Sync\r\n\
         Message-ID: <ms-fallback-meeting@contoso.test>\r\n\
         Date: Tue, 29 Dec 2026 14:00:00 +0000\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/alternative; boundary=\"ms-fb-bnd\"\r\n\r\n\
         --ms-fb-bnd\r\n\
         Content-Type: text/plain; charset=UTF-8\r\n\r\n\
         Join Hybrid Fallback Sync\r\n\
         --ms-fb-bnd\r\n\
         Content-Type: text/calendar; charset=UTF-8; method=REQUEST\r\n\r\n\
         {ics_meeting}\r\n\
         --ms-fb-bnd--\r\n"
    );

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [{
                "id": "fld-inbox",
                "displayName": "Inbox",
                "wellKnownName": "inbox",
                "childFolderCount": 0,
                "totalItemCount": 2
            }]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders/fld-inbox/messages/delta"))
        .respond_with(GraphSelectValidatingResponder {
            ok_count: None,
            bad_request_count: None,
            allow_event_message_cast: false,
            allow_file_attachment_cast: false,
            empty_400_body: false,
            body: json!({
                "value": [
                    {
                        "id": "ms-fb-normal",
                        "conversationId": "ms-conv-fb-normal",
                        "parentFolderId": "fld-inbox",
                        "internetMessageId": "<ms-fb-normal@contoso.test>",
                        "subject": "Regular Update",
                        "from": {"emailAddress": {"name": "PM", "address": "pm@contoso.test"}},
                        "toRecipients": [{"emailAddress": {"name": "Alex", "address": "alex@contoso.test"}}],
                        "isRead": false,
                        "isDraft": false,
                        "hasAttachments": false,
                        "flag": {"flagStatus": "notFlagged"},
                        "receivedDateTime": "2026-12-29T13:55:00Z",
                        "bodyPreview": "Regular message preview"
                    },
                    {
                        "id": "ms-fb-meeting",
                        "conversationId": "ms-conv-fb-meeting",
                        "parentFolderId": "fld-inbox",
                        "internetMessageId": "<ms-fallback-meeting@contoso.test>",
                        "subject": "Hybrid Fallback Sync",
                        "from": {"emailAddress": {"name": "Lead", "address": "lead@contoso.test"}},
                        "toRecipients": [{"emailAddress": {"name": "Alex", "address": "alex@contoso.test"}}],
                        "isRead": false,
                        "isDraft": false,
                        "hasAttachments": false,
                        "flag": {"flagStatus": "notFlagged"},
                        "receivedDateTime": "2026-12-29T14:00:00Z",
                        "bodyPreview": "Join Hybrid Fallback Sync"
                    }
                ],
                "@odata.deltaLink": format!("{base}/me/mailFolders/fld-inbox/messages/delta?deltatoken=d3")
            }),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/ms-fb-normal"))
        .respond_with(GraphSelectValidatingResponder {
            ok_count: Some(Arc::clone(&base_select_ok_calls)),
            bad_request_count: Some(Arc::clone(&cast_bad_request_calls)),
            allow_event_message_cast: false,
            allow_file_attachment_cast: false,
            empty_400_body: true,
            body: json!({
                "id": "ms-fb-normal",
                "conversationId": "ms-conv-fb-normal",
                "parentFolderId": "fld-inbox",
                "internetMessageId": "<ms-fb-normal@contoso.test>",
                "subject": "Regular Update",
                "from": {"emailAddress": {"name": "PM", "address": "pm@contoso.test"}},
                "toRecipients": [{"emailAddress": {"name": "Alex", "address": "alex@contoso.test"}}],
                "isRead": false,
                "isDraft": false,
                "hasAttachments": false,
                "flag": {"flagStatus": "notFlagged"},
                "receivedDateTime": "2026-12-29T13:55:00Z",
                "bodyPreview": "Regular message preview",
                "body": {"contentType": "html", "content": "<p>Regular message body</p>"},
                "attachments": []
            }),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/ms-fb-meeting"))
        .respond_with(GraphSelectValidatingResponder {
            ok_count: Some(Arc::clone(&base_select_ok_calls)),
            bad_request_count: Some(Arc::clone(&cast_bad_request_calls)),
            allow_event_message_cast: true,
            allow_file_attachment_cast: false,
            empty_400_body: false,
            body: json!({
                "@odata.type": "#microsoft.graph.eventMessage",
                "id": "ms-fb-meeting",
                "conversationId": "ms-conv-fb-meeting",
                "parentFolderId": "fld-inbox",
                "internetMessageId": "<ms-fallback-meeting@contoso.test>",
                "subject": "Hybrid Fallback Sync",
                "from": {"emailAddress": {"name": "Lead", "address": "lead@contoso.test"}},
                "toRecipients": [{"emailAddress": {"name": "Alex", "address": "alex@contoso.test"}}],
                "isRead": false,
                "isDraft": false,
                "hasAttachments": false,
                "flag": {"flagStatus": "notFlagged"},
                "receivedDateTime": "2026-12-29T14:00:00Z",
                "bodyPreview": "Join Hybrid Fallback Sync",
                "body": {"contentType": "html", "content": "<p>Join Hybrid Fallback Sync</p>"},
                "attachments": []
            }),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/ms-fb-meeting/$value"))
        .respond_with(CountingBytesResponder {
            count: Arc::clone(&raw_meeting_calls),
            bytes: raw_meeting_mime.into_bytes(),
        })
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_account(&store, ProviderKind::MicrosoftGraph, "alex@contoso.test");
    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(
            &account.primary_email,
            Arc::new(StaticToken("ms-tok".into())),
        )
        .with_base_url(&base)
        .with_recent_full_body_count(10),
    )
    .expect("graph driver");

    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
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

    handle
        .sync_now()
        .await
        .expect("sync succeeds via base $select fallback");
    wait_for_condition(
        "both normal and meeting threads synced after 400 fallback",
        Duration::from_secs(3),
        || active_threads(&store, account.id).len() == 2,
    )
    .await;

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_idle = false;
    while !saw_idle {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, dirty_rx.recv()).await {
            Ok(Ok(DirtyEvent::SyncStatusChanged {
                account_id,
                state: SyncState::Idle,
            })) if account_id == account.id => {
                saw_idle = true;
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
    }
    assert!(
        saw_idle,
        "coordinator must reach SyncState::Idle after fallback"
    );

    assert_eq!(cast_bad_request_calls.load(Ordering::SeqCst), 2);
    assert_eq!(base_select_ok_calls.load(Ordering::SeqCst), 2);
    assert_eq!(raw_meeting_calls.load(Ordering::SeqCst), 1);

    let threads = active_threads(&store, account.id);
    let normal_thr = threads
        .iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("ms-conv-fb-normal"))
        .expect("ms-conv-fb-normal");
    assert!(!normal_thr.has_calendar_invite);
    let normal_detail = store
        .get_thread_detail(normal_thr.id)
        .expect("normal detail")
        .expect("exists");
    assert_eq!(
        normal_detail.messages[0].body_cache_state,
        BodyCacheState::BodyCached
    );

    let meeting_thr = threads
        .iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("ms-conv-fb-meeting"))
        .expect("ms-conv-fb-meeting");
    assert!(meeting_thr.has_calendar_invite);
    let meeting_detail = store
        .get_thread_detail(meeting_thr.id)
        .expect("meeting detail")
        .expect("exists");
    assert_eq!(meeting_detail.invite_links.len(), 1);
    assert_eq!(
        meeting_detail.invite_links[0].ical_uid,
        "graph-fallback-meeting@contoso.test"
    );
    let meeting_ast = store
        .blobs()
        .read_email_ast(
            meeting_detail.messages[0]
                .sanitized_html_relpath
                .as_deref()
                .expect("ast"),
        )
        .expect("read fallback meeting ast");
    assert_eq!(
        meeting_ast
            .calendar_banner
            .as_ref()
            .map(|b| b.summary.as_str()),
        Some("Hybrid Fallback Sync")
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn coordinator_self_heals_stored_calendar_invites_and_never_loops_on_malformed_ics() {
    let server = MockServer::start().await;
    let valid_full_calls = Arc::new(AtomicUsize::new(0));
    let malformed_full_calls = Arc::new(AtomicUsize::new(0));

    let valid_ics = sample_invite_ics(
        "self-heal-valid@algorix.io",
        "[TIPS] 연구비 집행 후 처리",
        "organizer@algorix.io",
        "mingeon.kim@algorix.io",
    );
    let valid_ics_b64 = URL_SAFE_NO_PAD.encode(valid_ics.as_bytes());
    let malformed_ics_b64 = URL_SAFE_NO_PAD.encode(b"NOT-A-VALID-ICS-PAYLOAD");

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [{ "id": "INBOX", "name": "INBOX", "type": "system" }]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "historyId": "500"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/msg-heal-valid"))
        .and(query_param("format", "full"))
        .respond_with(CountingJsonResponder {
            count: Arc::clone(&valid_full_calls),
            body: json!({
                "id": "msg-heal-valid",
                "threadId": "thr-heal-valid",
                "labelIds": ["INBOX", "UNREAD"],
                "snippet": "Valid invite body",
                "internalDate": "1798550045000",
                "payload": {
                    "mimeType": "multipart/mixed",
                    "headers": [
                        { "name": "From", "value": "Organizer <organizer@algorix.io>" },
                        { "name": "To", "value": "mingeon.kim@algorix.io" },
                        { "name": "Subject", "value": "Invitation: [TIPS] 연구비 집행 후 처리" },
                        { "name": "Message-ID", "value": "<msg-heal-valid@algorix.io>" },
                        { "name": "Date", "value": "Tue, 29 Dec 2026 13:14:05 +0000" }
                    ],
                    "parts": [
                        {
                            "partId": "0",
                            "mimeType": "text/plain",
                            "body": { "size": 17, "data": URL_SAFE_NO_PAD.encode("Valid invite body") }
                        },
                        {
                            "partId": "1",
                            "mimeType": "application/ics",
                            "filename": "invite.ics",
                            "headers": [
                                { "name": "Content-Disposition", "value": "attachment; filename=\"invite.ics\"" }
                            ],
                            "body": { "attachmentId": "att-valid-ics", "size": valid_ics.len() }
                        }
                    ]
                }
            }),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(
            "/gmail/v1/users/me/messages/msg-heal-valid/attachments/att-valid-ics",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "size": valid_ics.len(),
            "data": valid_ics_b64
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/msg-heal-bad"))
        .and(query_param("format", "full"))
        .respond_with(CountingJsonResponder {
            count: Arc::clone(&malformed_full_calls),
            body: json!({
                "id": "msg-heal-bad",
                "threadId": "thr-heal-bad",
                "labelIds": ["INBOX"],
                "snippet": "Broken invite body",
                "internalDate": "1798550000000",
                "payload": {
                    "mimeType": "multipart/mixed",
                    "headers": [
                        { "name": "From", "value": "Broken <broken@algorix.io>" },
                        { "name": "To", "value": "mingeon.kim@algorix.io" },
                        { "name": "Subject", "value": "Malformed invite" },
                        { "name": "Message-ID", "value": "<msg-heal-bad@algorix.io>" },
                        { "name": "Date", "value": "Tue, 29 Dec 2026 13:10:00 +0000" }
                    ],
                    "parts": [
                        {
                            "partId": "0",
                            "mimeType": "text/plain",
                            "body": { "size": 18, "data": URL_SAFE_NO_PAD.encode("Broken invite body") }
                        },
                        {
                            "partId": "1",
                            "mimeType": "application/ics",
                            "filename": "broken.ics",
                            "headers": [
                                { "name": "Content-Disposition", "value": "attachment; filename=\"broken.ics\"" }
                            ],
                            "body": { "attachmentId": "att-bad-ics", "size": 23 }
                        }
                    ]
                }
            }),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(
            "/gmail/v1/users/me/messages/msg-heal-bad/attachments/att-bad-ics",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "size": 23,
            "data": malformed_ics_b64
        })))
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_account(&store, ProviderKind::GoogleApi, "mingeon.kim@algorix.io");
    store
        .update_mail_sync_cursor(
            account.id,
            &SyncCursor::Gmail {
                history_id: Some("500".to_string()),
                backfill_page_token: None,
            },
        )
        .expect("seed cursor");

    let inbox_id = CollectionId::new_v7();
    let now = Utc::now();
    let seed_broken_cached_message =
        |remote_id: &str,
         remote_thread_id: &str,
         subject: &str,
         att_id: &str,
         filename: &str,
         received_at: chrono::DateTime<Utc>| {
            let msg_id = MessageId::new_v7();
            let raw_eml = format!(
                "From: Organizer <organizer@algorix.io>\r\n\
             To: mingeon.kim@algorix.io\r\n\
             Subject: {subject}\r\n\
             Message-ID: <{remote_id}@algorix.io>\r\n\
             MIME-Version: 1.0\r\n\
             Content-Type: text/plain; charset=UTF-8\r\n\r\n\
             Body without text/calendar\r\n"
            );
            let raw_blob = store
                .blobs()
                .write_raw_eml(account.id, raw_eml.as_bytes())
                .expect("write raw eml");
            let message = Message {
                id: msg_id,
                thread_id: ThreadId::new_v7(),
                account_id: account.id,
                remote_id: remote_id.to_string(),
                rfc_message_id: Some(format!("<{remote_id}@algorix.io>")),
                header_fingerprint: format!("fp-{remote_id}"),
                orphaned_at: None,
                in_reply_to: None,
                references: Vec::new(),
                from: vec![EmailAddress::new(Some("Organizer"), "organizer@algorix.io")],
                to: vec![EmailAddress::new(None::<String>, "mingeon.kim@algorix.io")],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: Vec::new(),
                subject: subject.to_string(),
                novel_snippet: "Body without text/calendar".to_string(),
                plain_search_text: "Body without text/calendar".to_string(),
                sent_at: received_at,
                received_at,
                is_unread: true,
                is_starred: false,
                is_draft: false,
                is_optimistic_send: false,
                body_cache_state: BodyCacheState::BodyCached,
                sanitized_html_relpath: None,
                quoted_html_relpath: None,
                raw_eml_relpath: Some(raw_blob.relpath),
            };
            let attachment = AttachmentMeta {
                id: AttachmentId::new_v7(),
                message_id: msg_id,
                thread_id: message.thread_id,
                remote_part_id: format!("gmail:{remote_id}:{att_id}"),
                filename: filename.to_string(),
                mime_type: "application/ics".to_string(),
                byte_size: 1040,
                content_id: None,
                is_inline: false,
                is_calendar_invite: true,
                sha256_hex: None,
                local_cache_relpath: None,
            };
            (
                msg_id,
                IngestMessage {
                    message,
                    remote_thread_id: Some(remote_thread_id.to_string()),
                    collection_ids: vec![(inbox_id, None)],
                    attachments: vec![attachment],
                    invite_links: Vec::new(),
                },
            )
        };

    let (valid_msg_id, valid_ingest) = seed_broken_cached_message(
        "msg-heal-valid",
        "thr-heal-valid",
        "Invitation: [TIPS] 연구비 집행 후 처리",
        "att-valid-ics",
        "invite.ics",
        now,
    );
    let (bad_msg_id, bad_ingest) = seed_broken_cached_message(
        "msg-heal-bad",
        "thr-heal-bad",
        "Malformed invite",
        "att-bad-ics",
        "broken.ics",
        now - chrono::Duration::seconds(10),
    );
    let batch = MailSyncBatch {
        collections: vec![Collection {
            id: inbox_id,
            account_id: account.id,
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
        }],
        upserted_messages: vec![valid_ingest, bad_ingest],
        ..MailSyncBatch::default()
    };
    store
        .apply_mail_sync_batch(account.id, batch)
        .expect("seed broken cached invites");

    let missing_before = store
        .messages_missing_calendar_invites(account.id, 50)
        .expect("query missing invites");
    assert_eq!(missing_before.len(), 2);
    assert!(missing_before.contains(&valid_msg_id));
    assert!(missing_before.contains(&bad_msg_id));

    let valid_tid = store
        .get_message_thread_id(valid_msg_id)
        .expect("valid tid")
        .expect("exists");
    let bad_tid = store
        .get_message_thread_id(bad_msg_id)
        .expect("bad tid")
        .expect("exists");
    assert!(
        !store
            .get_thread_summary(valid_tid)
            .expect("summary")
            .expect("exists")
            .has_calendar_invite
    );

    let gmail_cfg = GmailApiConfig::default()
        .with_base_url(server.uri())
        .with_http_config(GoogleHttpConfig {
            timeout: Duration::from_secs(5),
            max_retries: 1,
            retry_base_delay: Duration::from_millis(20),
        });
    let driver =
        GmailApiDriver::new(Arc::new(StaticToken("tok".into())), gmail_cfg).expect("gmail driver");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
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

    handle
        .sync_now()
        .await
        .expect("first sync triggers self-heal");
    wait_for_condition(
        "stored calendar invite self-healed",
        Duration::from_secs(3),
        || {
            store
                .get_thread_summary(valid_tid)
                .ok()
                .flatten()
                .is_some_and(|s| s.has_calendar_invite)
                && malformed_full_calls.load(Ordering::SeqCst) == 1
        },
    )
    .await;

    let valid_detail = store
        .get_thread_detail(valid_tid)
        .expect("valid detail")
        .expect("exists");
    assert_eq!(valid_detail.invite_links.len(), 1);
    assert_eq!(
        valid_detail.invite_links[0].ical_uid,
        "self-heal-valid@algorix.io"
    );
    assert_eq!(
        valid_detail.invite_links[0].itip_method,
        ItipMethod::Request
    );
    let valid_ast = store
        .blobs()
        .read_email_ast(
            valid_detail.messages[0]
                .sanitized_html_relpath
                .as_deref()
                .expect("ast"),
        )
        .expect("read ast");
    assert!(valid_ast.calendar_banner.is_some());

    let saw_valid_thread_changed = tokio::time::timeout(Duration::from_secs(3), async {
        while let Ok(event) = dirty_rx.recv().await {
            if let DirtyEvent::ThreadsChanged { thread_ids, .. } = event
                && thread_ids.contains(&valid_tid)
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        saw_valid_thread_changed,
        "self-heal must publish DirtyEvent::ThreadsChanged"
    );

    let bad_detail = store
        .get_thread_detail(bad_tid)
        .expect("bad detail")
        .expect("exists");
    assert!(bad_detail.invite_links.is_empty());
    assert_eq!(valid_full_calls.load(Ordering::SeqCst), 1);
    assert_eq!(malformed_full_calls.load(Ordering::SeqCst), 1);

    handle.sync_now().await.expect("second sync");
    handle
        .rehydrate_message(bad_msg_id)
        .await
        .expect("guarded rehydrate");
    handle
        .rehydrate_message(bad_msg_id)
        .await
        .expect("guarded rehydrate again");
    assert_eq!(malformed_full_calls.load(Ordering::SeqCst), 1);

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn imap_selective_sync_hydrates_octet_stream_ics_filename_as_calendar_invite() {
    let (ca_der, acceptor) = imap_server::loopback_tls();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();

    let header_raw = concat!(
        "From: Organizer <organizer@example.test>\r\n",
        "To: user@example.test\r\n",
        "Subject: Octet-Stream ICS Invite\r\n",
        "Message-ID: <imap-ics-1@example.test>\r\n",
        "Date: Tue, 29 Dec 2026 13:30:00 +0000\r\n",
        "\r\n"
    )
    .as_bytes()
    .to_vec();
    let plain_bytes = b"Please see attached calendar invite.".to_vec();
    let ics_text = sample_invite_ics(
        "imap-octet-ics@example.test",
        "IMAP Filename Parity Meeting",
        "organizer@example.test",
        "user@example.test",
    );
    let ics_b64 = BASE64_STANDARD.encode(ics_text.as_bytes()).into_bytes();

    let server_task = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let acceptor = acceptor.clone();
            let header_raw = header_raw.clone();
            let plain_bytes = plain_bytes.clone();
            let ics_b64 = ics_b64.clone();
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
                    match cmd.to_ascii_uppercase().as_str() {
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
                                        "* 1 EXISTS\r\n* OK [UIDVALIDITY 9] ok\r\n* OK [UIDNEXT 2] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n"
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
                                    "(\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 36 1 NIL NIL NIL NIL)",
                                    "(\"APPLICATION\" \"OCTET-STREAM\" (\"NAME\" \"Invite.ICS\") NIL NIL \"BASE64\" 512 NIL (\"ATTACHMENT\" (\"FILENAME\" \"Invite.ICS\")) NIL NIL)",
                                    "(\"APPLICATION\" \"PDF\" (\"NAME\" \"agenda.pdf\") NIL NIL \"BASE64\" 1048576 NIL (\"ATTACHMENT\" (\"FILENAME\" \"agenda.pdf\")) NIL NIL)",
                                    " \"MIXED\" (\"BOUNDARY\" \"mix-ics\") NIL NIL NIL)"
                                );
                                let prefix = format!(
                                    "* 1 FETCH (UID 1 FLAGS () INTERNALDATE \"29-Dec-2026 13:30:00 +0000\" RFC822.SIZE 1049600 BODYSTRUCTURE {bs} BODY[HEADER] {{{}}}\r\n",
                                    header_raw.len()
                                );
                                let _ = write_half.write_all(prefix.as_bytes()).await;
                                let _ = write_half.write_all(&header_raw).await;
                                let _ = write_half
                                    .write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes())
                                    .await;
                            } else if rest_upper.contains("BODY.PEEK[1]")
                                && rest_upper.contains("BODY.PEEK[2]")
                            {
                                let prefix1 = format!(
                                    "* 1 FETCH (UID 1 FLAGS () INTERNALDATE \"29-Dec-2026 13:30:00 +0000\" BODY[1] {{{}}}\r\n",
                                    plain_bytes.len()
                                );
                                let _ = write_half.write_all(prefix1.as_bytes()).await;
                                let _ = write_half.write_all(&plain_bytes).await;
                                let prefix2 = format!(" BODY[2] {{{}}}\r\n", ics_b64.len());
                                let _ = write_half.write_all(prefix2.as_bytes()).await;
                                let _ = write_half.write_all(&ics_b64).await;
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
    wait_for_condition("IMAP .ics thread synced", Duration::from_secs(3), || {
        active_threads(&store, account.id).len() == 1
    })
    .await;

    let threads = active_threads(&store, account.id);
    assert!(threads[0].has_calendar_invite);
    let detail = store
        .get_thread_detail(threads[0].id)
        .expect("detail")
        .expect("exists");
    assert_eq!(detail.invite_links.len(), 1);
    assert_eq!(
        detail.invite_links[0].ical_uid,
        "imap-octet-ics@example.test"
    );
    assert_eq!(detail.invite_links[0].itip_method, ItipMethod::Request);
    let raw_eml = store
        .blobs()
        .read_raw_eml(
            detail.messages[0].raw_eml_relpath.as_deref().expect("eml"),
            None,
        )
        .expect("read eml");
    assert!(
        String::from_utf8_lossy(&raw_eml)
            .contains("Content-Type: text/calendar; charset=UTF-8; method=REQUEST")
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
    server_task.abort();
}

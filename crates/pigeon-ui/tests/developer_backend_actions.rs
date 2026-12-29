use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use pigeon_ai::{AiSettings, SecretString};
use pigeon_connector::PimStoreMailAdapter;
use pigeon_connector::coordinator::{AccountCoordinator, CoordinatorConfig, CoordinatorConnection};
use pigeon_connector::driver::ConnectorError;
use pigeon_connector::google_api::{GmailApiConfig, GmailApiDriver, GoogleHttpConfig};
use pigeon_connector::google_cal_oauth::BearerTokenProvider;
use pigeon_core::model::{
    Account, AccountId, AccountSettings, BodyCacheState, CalendarCapabilities, Collection,
    CollectionId, CollectionKind, FolderPath, InboxFilterMode, Message, MessageId,
    ProviderCapabilities, ProviderKind, PushTransportMode, SignatureTemplate, SyncCursor,
    SystemRole, ThreadId,
};
use pigeon_store::{
    CalDavOAuthCredentials, CredentialVault, IngestMessage, MailSyncBatch, MemoryCredentialVault,
    PimStore, StoreConfig, imap_password_key,
};
use pigeon_ui::SqliteMailUiBackend;
use pigeon_ui::bridge::{DeveloperDiagnostics, MailUiBackend, ThreadListQuery};
use pigeon_ui::preferences::{PREFERENCES_FILE_NAME, Preferences};
use serde_json::json;
use tempfile::TempDir;
use wiremock::matchers::{method, path, path_regex, query_param};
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

fn open_backend() -> (
    TempDir,
    Arc<MemoryCredentialVault>,
    PimStore,
    SqliteMailUiBackend,
) {
    let dir = TempDir::new().expect("tempdir");
    let vault = Arc::new(MemoryCredentialVault::new());
    let store = PimStore::open(
        StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
        vault.clone(),
    )
    .expect("open store");
    let handle = tokio::runtime::Handle::current();
    let backend = SqliteMailUiBackend::new(store.clone(), handle);
    (dir, vault, store, backend)
}

fn seed_account(
    store: &PimStore,
    provider: ProviderKind,
    email: &str,
    cursor: SyncCursor,
) -> Account {
    let account = Account {
        id: AccountId::new_v7(),
        provider,
        primary_email: email.to_string(),
        display_name: "Dev Tester".to_string(),
        accent_color_hex: 0x3b82f6,
        mail_sync_cursor: cursor,
        mail_capabilities: ProviderCapabilities::google_api_default(),
        cal_capabilities: CalendarCapabilities::google_api_default(),
        settings: AccountSettings::default(),
        created_at: Utc::now(),
    };
    store.upsert_account(&account).expect("upsert account");
    account
}

fn seed_inbox(store: &PimStore, account_id: AccountId) -> Collection {
    let inbox = Collection {
        id: CollectionId::new_v7(),
        account_id,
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
    };
    store.upsert_collection(&inbox).expect("upsert inbox");
    inbox
}

fn seed_message(
    store: &PimStore,
    account_id: AccountId,
    inbox_id: CollectionId,
    remote_id: &str,
    subject: &str,
    state: BodyCacheState,
    raw_eml: Option<&[u8]>,
) -> (ThreadId, MessageId) {
    let raw_relpath = raw_eml.map(|bytes| {
        store
            .blobs()
            .write_raw_eml(account_id, bytes)
            .expect("write raw eml")
            .relpath
    });
    let msg_id = MessageId::new_v7();
    let ast_relpath = if state == BodyCacheState::BodyCached {
        let ast =
            pigeon_core::email_ast::build_email_ast(&pigeon_core::email_ast::EmailBodyInput {
                html: None,
                plain_text: Some("Body text"),
                known_cids: &std::collections::BTreeSet::new(),
                calendar_banner: None,
            });
        Some(
            store
                .blobs()
                .write_email_ast(account_id, msg_id, &ast)
                .expect("write ast"),
        )
    } else {
        None
    };

    let msg = Message {
        id: msg_id,
        thread_id: ThreadId::new_v7(),
        account_id,
        remote_id: remote_id.to_string(),
        rfc_message_id: Some(format!("<{remote_id}@example.test>")),
        header_fingerprint: remote_id.to_string(),
        orphaned_at: None,
        in_reply_to: None,
        references: Vec::new(),
        from: vec![pigeon_core::model::EmailAddress::new(
            Some("Sender"),
            "sender@example.test",
        )],
        to: vec![pigeon_core::model::EmailAddress::new(
            None::<&str>,
            "dev@example.test",
        )],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: subject.to_string(),
        novel_snippet: "snippet".to_string(),
        plain_search_text: "snippet".to_string(),
        sent_at: Utc::now(),
        received_at: Utc::now(),
        is_unread: true,
        is_starred: false,
        is_draft: false,
        is_optimistic_send: false,
        body_cache_state: state,
        sanitized_html_relpath: ast_relpath,
        quoted_html_relpath: None,
        raw_eml_relpath: raw_relpath,
    };

    let mut batch = MailSyncBatch::default();
    batch.upserted_messages.push(IngestMessage {
        message: msg,
        remote_thread_id: Some(format!("thr-{remote_id}")),
        collection_ids: vec![(inbox_id, None)],
        attachments: Vec::new(),
        invite_links: Vec::new(),
    });
    let touched = store
        .apply_mail_sync_batch(account_id, batch)
        .expect("apply batch");
    (touched[0], msg_id)
}

#[tokio::test]
async fn reset_all_local_data_wipes_db_blobs_credentials_and_prefs_with_zero_remote_deletes() {
    let remote = MockServer::start().await;
    let remote_delete_hits = Arc::new(AtomicUsize::new(0));
    let remote_delete_hits_bg = Arc::clone(&remote_delete_hits);

    struct ForbidDeleteResponder(Arc<AtomicUsize>);
    impl Respond for ForbidDeleteResponder {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            self.0.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(500)
        }
    }

    Mock::given(method("DELETE"))
        .respond_with(ForbidDeleteResponder(Arc::clone(&remote_delete_hits_bg)))
        .mount(&remote)
        .await;
    Mock::given(method("POST"))
        .and(path_regex(".*(trash|delete|batchDelete).*"))
        .respond_with(ForbidDeleteResponder(remote_delete_hits_bg))
        .mount(&remote)
        .await;

    let (dir, vault, store, backend) = open_backend();
    let account = seed_account(
        &store,
        ProviderKind::GoogleApi,
        "dev@example.test",
        SyncCursor::Gmail {
            history_id: Some("999".to_string()),
            backfill_page_token: None,
        },
    );
    let inbox = seed_inbox(&store, account.id);
    seed_message(
        &store,
        account.id,
        inbox.id,
        "m-1",
        "Local Message",
        BodyCacheState::BodyCached,
        Some(b"From: a@example.test\r\nSubject: Local Message\r\n\r\nHello"),
    );

    vault
        .set_password(&imap_password_key(account.id), "secret-pw")
        .expect("set pw");
    vault
        .set_caldav_oauth(
            account.id,
            &CalDavOAuthCredentials {
                client_id: "cid".to_string(),
                client_secret: None,
                refresh_token: "rt".to_string(),
                access_token: Some("at".to_string()),
                expires_at: None,
                mail_xoauth2: true,
            },
        )
        .expect("set oauth");

    let prefs_path = dir.path().join(PREFERENCES_FILE_NAME);
    let custom_prefs = Preferences {
        sidebar_open: false,
        ..Preferences::default()
    };
    std::fs::write(
        &prefs_path,
        serde_json::to_vec_pretty(&custom_prefs).expect("prefs json"),
    )
    .expect("write prefs");
    backend
        .upsert_signature_template(SignatureTemplate::new("Work", "Regards", false))
        .expect("save sig");

    let ai_on = AiSettings {
        enabled: true,
        ..AiSettings::default()
    };
    backend.save_ai_settings(&ai_on).expect("turn AI on");
    let key = SecretString::new("sk-secret");
    backend.save_ai_key("anthropic", key).expect("save key");

    assert_eq!(backend.accounts().len(), 1);
    assert!(store.blobs().total_bytes() > 0);

    backend
        .reset_all_local_data()
        .await
        .expect("reset_all_local_data");

    assert!(backend.accounts().is_empty(), "all accounts must be wiped");
    assert!(
        backend.list_threads(&ThreadListQuery::default()).is_empty(),
        "all threads must be wiped"
    );
    assert_eq!(store.blobs().total_bytes(), 0, "all blobs must be wiped");
    assert!(
        vault
            .get_password(&imap_password_key(account.id))
            .expect("vault")
            .is_none(),
        "password secret must be cleared"
    );
    assert!(
        vault.get_caldav_oauth(account.id).expect("vault").is_none(),
        "oauth secret must be cleared"
    );
    let reset_prefs: Preferences =
        serde_json::from_slice(&std::fs::read(&prefs_path).expect("read prefs"))
            .expect("parse reset prefs");
    assert_eq!(reset_prefs, Preferences::default());
    assert!(backend.signature_templates().is_empty());
    assert_eq!(backend.ai_settings(), AiSettings::default());
    assert!(!backend.has_ai_key("anthropic").expect("vault"));
    assert_eq!(
        remote_delete_hits.load(Ordering::SeqCst),
        0,
        "factory reset must NEVER send remote delete/trash mutations"
    );
}

#[tokio::test]
async fn clear_local_sync_cache_preserves_account_and_credentials_while_wiping_cache() {
    let (_dir, vault, store, backend) = open_backend();
    let account = seed_account(
        &store,
        ProviderKind::GoogleApi,
        "keepme@example.test",
        SyncCursor::Gmail {
            history_id: Some("999".to_string()),
            backfill_page_token: None,
        },
    );
    let inbox = seed_inbox(&store, account.id);
    seed_message(
        &store,
        account.id,
        inbox.id,
        "m-cache-1",
        "Cached Message",
        BodyCacheState::BodyCached,
        Some(b"From: a@example.test\r\nSubject: Cached Message\r\n\r\nBody"),
    );
    vault
        .set_password(&imap_password_key(account.id), "keep-secret")
        .expect("set pw");

    backend
        .clear_local_sync_cache()
        .await
        .expect("clear_local_sync_cache");

    let accounts = backend.accounts();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].id, account.id);
    assert_eq!(accounts[0].mail_sync_cursor, SyncCursor::None);
    assert_eq!(
        vault
            .get_password(&imap_password_key(account.id))
            .expect("vault")
            .as_deref()
            .map(String::as_str),
        Some("keep-secret")
    );
    assert!(backend.list_threads(&ThreadListQuery::default()).is_empty());
    assert_eq!(store.blobs().total_bytes(), 0);
}

/// Only this Mac knows about a change that has not reached the server.
#[tokio::test]
async fn the_cache_stays_while_a_change_waits_for_the_server() {
    let (_dir, _vault, store, backend) = open_backend();
    let account = seed_account(
        &store,
        ProviderKind::GoogleApi,
        "busy@example.test",
        SyncCursor::None,
    );
    let inbox = seed_inbox(&store, account.id);
    let (thread, _) = seed_message(
        &store,
        account.id,
        inbox.id,
        "m-waiting-1",
        "Waiting",
        BodyCacheState::HeadersOnly,
        None,
    );
    backend.set_thread_starred(thread, true).expect("star");

    let refused = backend.clear_local_sync_cache().await;
    let refused = refused.expect_err("a change waits");
    assert!(
        refused.message().contains("pending changes"),
        "{}",
        refused.message()
    );
    assert_eq!(backend.list_threads(&ThreadListQuery::default()).len(), 1);
}

#[tokio::test]
async fn rebuild_email_ast_cache_and_developer_diagnostics_report_truthful_counts() {
    let (_dir, _vault, store, backend) = open_backend();
    let account = seed_account(
        &store,
        ProviderKind::GoogleApi,
        "diag@example.test",
        SyncCursor::Gmail {
            history_id: Some("999".to_string()),
            backfill_page_token: None,
        },
    );
    let inbox = seed_inbox(&store, account.id);

    seed_message(
        &store,
        account.id,
        inbox.id,
        "h-1",
        "Hydrated One",
        BodyCacheState::BodyCached,
        Some(b"From: a@example.test\r\nSubject: Hydrated One\r\n\r\nHello 1"),
    );
    seed_message(
        &store,
        account.id,
        inbox.id,
        "h-2",
        "Garbled \u{FFFD} Subject",
        BodyCacheState::BodyCached,
        Some(b"From: a@example.test\r\nSubject: Repaired Subject\r\n\r\nHello 2"),
    );
    for idx in 1..=3 {
        seed_message(
            &store,
            account.id,
            inbox.id,
            &format!("hdr-{idx}"),
            &format!("Header Only {idx}"),
            BodyCacheState::HeadersOnly,
            None,
        );
    }

    let diag: DeveloperDiagnostics = backend.developer_diagnostics();
    assert_eq!(diag.total_messages, 5);
    assert_eq!(diag.hydrated_messages, 2);
    assert_eq!(diag.header_only_messages, 3);
    assert!(diag.sqlite_bytes > 0);
    assert!(diag.blobs_bytes > 0);
    assert_eq!(diag.accounts.len(), 1);
    assert_eq!(diag.accounts[0].account_id, account.id);
    assert_eq!(diag.accounts[0].provider, ProviderKind::GoogleApi);
    assert_eq!(
        diag.accounts[0].push_mode,
        PushTransportMode::PollingFallback
    );

    let refreshed = backend
        .rebuild_email_ast_cache()
        .expect("rebuild_email_ast_cache");
    assert_eq!(refreshed, 2);

    let threads = store
        .list_threads(&pigeon_store::ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 100,
            cursor: None,
        })
        .expect("list threads")
        .items;
    assert!(
        threads.iter().any(|t| t.subject == "Repaired Subject"),
        "expected garbled subject repaired from raw EML"
    );
}

#[tokio::test]
async fn stage_attachment_for_preview_downloads_lazy_attachment_once_and_caches_in_blobs() {
    let server = MockServer::start().await;
    let att_hits = Arc::new(AtomicUsize::new(0));
    let att_hits_bg = Arc::clone(&att_hits);
    let pdf_bytes = b"%PDF-1.7\nOn-demand cached QuickLook PDF\n".to_vec();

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
            "emailAddress": "ql@example.test",
            "historyId": "777"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [{ "id": "ql-msg-1", "threadId": "ql-thr-1" }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/ql-msg-1"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "ql-msg-1",
            "threadId": "ql-thr-1",
            "labelIds": ["INBOX", "UNREAD"],
            "snippet": "Check attached spec",
            "internalDate": "1798189200000",
            "payload": {
                "mimeType": "multipart/mixed",
                "headers": [
                    { "name": "From", "value": "Sender <sender@example.test>" },
                    { "name": "To", "value": "ql@example.test" },
                    { "name": "Subject", "value": "Lazy QuickLook PDF" },
                    { "name": "Message-ID", "value": "<ql-1@example.test>" },
                    { "name": "Date", "value": "Thu, 24 Dec 2026 10:00:00 +0000" }
                ],
                "parts": [
                    {
                        "partId": "0",
                        "mimeType": "text/plain",
                        "body": { "size": 19, "data": URL_SAFE_NO_PAD.encode("Check attached spec") }
                    },
                    {
                        "partId": "1",
                        "mimeType": "application/pdf",
                        "filename": "spec-5mb.pdf",
                        "headers": [
                            { "name": "Content-Disposition", "value": "attachment; filename=\"spec-5mb.pdf\"" }
                        ],
                        "body": {
                            "attachmentId": "att-ql-1",
                            "size": 5_242_880u64
                        }
                    }
                ]
            }
        })))
        .mount(&server)
        .await;

    struct AttResponder {
        hits: Arc<AtomicUsize>,
        bytes: Vec<u8>,
    }
    impl Respond for AttResponder {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            self.hits.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(json!({
                "size": self.bytes.len(),
                "data": URL_SAFE_NO_PAD.encode(&self.bytes)
            }))
        }
    }

    Mock::given(method("GET"))
        .and(path(
            "/gmail/v1/users/me/messages/ql-msg-1/attachments/att-ql-1",
        ))
        .respond_with(AttResponder {
            hits: att_hits_bg,
            bytes: pdf_bytes.clone(),
        })
        .mount(&server)
        .await;

    let (_dir, _vault, store, backend) = open_backend();
    let account = seed_account(
        &store,
        ProviderKind::GoogleApi,
        "ql@example.test",
        SyncCursor::None,
    );

    let driver = GmailApiDriver::new(
        Arc::new(StaticToken("ya29.ql".into())),
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(GoogleHttpConfig {
                timeout: Duration::from_secs(5),
                max_retries: 2,
                retry_base_delay: Duration::from_millis(20),
            }),
    )
    .expect("gmail driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        backend.dirty_sender(),
        CoordinatorConfig {
            focused_poll_interval: Duration::from_secs(60),
            ..CoordinatorConfig::default()
        },
    );
    backend.register_coordinator(account.id, handle.clone());

    handle.sync_now().await.expect("sync");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while backend.list_threads(&ThreadListQuery::default()).is_empty() {
        assert!(std::time::Instant::now() < deadline, "sync timed out");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // Zero attachment download during sync or thread open.
    assert_eq!(att_hits.load(Ordering::SeqCst), 0);
    let threads = backend.list_threads(&ThreadListQuery::default());
    let detail = backend
        .load_thread_detail(threads[0].id)
        .expect("thread detail");
    assert_eq!(detail.attachments.len(), 1);
    assert_eq!(detail.attachments[0].filename, "spec-5mb.pdf");
    assert!(!detail.attachments[0].is_downloaded());
    assert_eq!(att_hits.load(Ordering::SeqCst), 0);

    // First explicit preview/download hits remote once and caches in blobs/.
    let att_id = detail.attachments[0].id;
    let backend_for_block = backend.clone();
    let staged_first =
        tokio::task::spawn_blocking(move || backend_for_block.stage_attachment_for_preview(att_id))
            .await
            .expect("join")
            .expect("stage first");
    assert_eq!(att_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read(&staged_first.local_path).expect("read cached"),
        pdf_bytes
    );

    // Second preview/download serves instantly from local cache with 0 remote calls.
    let backend_for_second = backend.clone();
    let staged_second = tokio::task::spawn_blocking(move || {
        backend_for_second.stage_attachment_for_preview(att_id)
    })
    .await
    .expect("join")
    .expect("stage second");
    assert_eq!(att_hits.load(Ordering::SeqCst), 1);
    assert_eq!(staged_second.local_path, staged_first.local_path);

    let detail_after = backend
        .load_thread_detail(threads[0].id)
        .expect("detail after");
    assert!(detail_after.attachments[0].is_downloaded());

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

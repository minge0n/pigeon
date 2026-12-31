use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{TimeZone, Utc};
use pigeon_connector::coordinator::{
    AccountCoordinator, CoordinatorCalendar, CoordinatorConfig, CoordinatorConnection,
};
use pigeon_connector::driver::{AccountSyncDriver, ConnectorError, RemoteSearchQuery};
use pigeon_connector::google_api::{
    GMAIL_ALL_MAIL_REMOTE_ID, GmailApiConfig, GmailApiDriver, GoogleCalendarApiConfig,
    GoogleCalendarConnector, GoogleHttpConfig,
};
use pigeon_connector::google_cal_oauth::BearerTokenProvider;
use pigeon_connector::{
    PimStoreCalendarAdapter, PimStoreMailAdapter, ProbeFailure, ProbeService, ProbeTimeouts,
    verify_google_oauth_account_for_services_with_endpoints,
};
use pigeon_core::ical::read_event_alarms;
use pigeon_core::model::{
    Account, AccountId, AccountSettings, Calendar, CalendarCapabilities, CalendarEvent, CalendarId,
    CollectionKind, DirtyEvent, EmailAddress, EventId, EventStatus, GoogleSignInServices,
    InboxFilterMode, ProviderCapabilities, ProviderKind, RecurrenceScope, RsvpStatus, SyncCursor,
    SyncState, SystemRole,
};
use pigeon_core::recurrence::{EventDraft, EventSeries, OccurrenceWindow};
use pigeon_store::{
    CalendarRangeQuery, CalendarRsvpRequest, CalendarSeriesKey, CalendarSyncBatch,
    DraftSaveRequest, FolderScope, IngestCalendarEvent, MemoryCredentialVault, PimStore,
    SendHoldRequest, StoreConfig, StoreError, ThreadListQuery, parse_search_query,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Mutex;
use wiremock::matchers::{header, method, path, query_param};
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

struct SingleFlightTokenProvider {
    current: Mutex<String>,
    refreshed_token: String,
    refresh_calls: AtomicUsize,
}

impl SingleFlightTokenProvider {
    fn new(initial: &str, refreshed: &str) -> Self {
        Self {
            current: Mutex::new(initial.to_string()),
            refreshed_token: refreshed.to_string(),
            refresh_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl BearerTokenProvider for SingleFlightTokenProvider {
    async fn bearer_token(&self) -> Result<Zeroizing<String>, ConnectorError> {
        Ok(Zeroizing::new(self.current.lock().await.clone()))
    }

    async fn invalidate_and_refresh(&self) -> Result<Zeroizing<String>, ConnectorError> {
        self.refresh_calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(15)).await;
        let mut guard = self.current.lock().await;
        *guard = self.refreshed_token.clone();
        Ok(Zeroizing::new(self.refreshed_token.clone()))
    }
}

fn open_test_store() -> (PimStore, TempDir) {
    let dir = TempDir::new().expect("tempdir");
    let store = PimStore::open(
        StoreConfig::new(dir.path().join("pigeon.db"), dir.path().join("blobs")),
        Arc::new(MemoryCredentialVault::new()),
    )
    .expect("open store");
    (store, dir)
}

fn seed_google_api_account(store: &PimStore, email: &str) -> Account {
    let account = Account {
        id: AccountId::new_v7(),
        provider: ProviderKind::GoogleApi,
        primary_email: email.to_string(),
        display_name: "Personal".to_string(),
        accent_color_hex: 0x3b82f6,
        mail_sync_cursor: SyncCursor::None,
        mail_capabilities: ProviderCapabilities::google_api_default(),
        cal_capabilities: CalendarCapabilities::google_api_default(),
        settings: AccountSettings::default(),
        created_at: Utc::now(),
    };
    store.upsert_account(&account).expect("upsert account");
    account
}

fn fast_http_config() -> GoogleHttpConfig {
    GoogleHttpConfig {
        timeout: Duration::from_secs(5),
        max_retries: 3,
        retry_base_delay: Duration::from_millis(5),
    }
}

fn fast_coordinator_config() -> CoordinatorConfig {
    CoordinatorConfig {
        focused_poll_interval: Duration::from_secs(60),
        background_ac_poll_interval: Duration::from_secs(120),
        battery_poll_interval: Duration::from_secs(300),
        outbox_batch_delay: Duration::from_millis(5),
        backfill_window_messages: 50,
        backfill_pause: Duration::from_millis(10),
        base_backoff: Duration::from_millis(10),
        max_backoff: Duration::from_millis(100),
        ..CoordinatorConfig::default()
    }
}

fn sample_rfc5322(from: &str, to: &str, subject: &str, msg_id: &str, body: &str) -> String {
    let raw = format!(
        "From: {from}\r\nTo: {to}\r\nSubject: {subject}\r\nDate: Fri, 25 Dec 2026 09:00:00 +0000\r\nMessage-ID: {msg_id}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n"
    );
    URL_SAFE_NO_PAD.encode(raw.as_bytes())
}

async fn wait_for_sync_idle(
    rx: &async_channel::Receiver<DirtyEvent>,
    account_id: AccountId,
) -> Vec<DirtyEvent> {
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut saw_syncing = false;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            panic!("timed out waiting for sync Idle; seen={seen:?}");
        }
        let ev = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("dirty event timeout")
            .expect("dirty channel open");
        let is_done = matches!(
            &ev,
            DirtyEvent::SyncStatusChanged {
                account_id: aid,
                state: SyncState::Idle,
            } if *aid == account_id && saw_syncing
        );
        if matches!(
            &ev,
            DirtyEvent::SyncStatusChanged {
                account_id: aid,
                state: SyncState::Syncing { .. },
            } if *aid == account_id
        ) {
            saw_syncing = true;
        }
        seen.push(ev);
        if is_done {
            return seen;
        }
    }
}

async fn wait_for_empty_mail_outbox(store: &PimStore, account_id: AccountId) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if store
            .list_pending_mail_outbox(account_id)
            .expect("list mail outbox")
            .is_empty()
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for mail outbox to drain"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

async fn wait_for_empty_calendar_outbox(store: &PimStore, account_id: AccountId) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if store
            .list_pending_calendar_outbox(account_id)
            .expect("list calendar outbox")
            .is_empty()
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for calendar outbox to drain"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn gmail_initial_sync_nested_labels_multi_membership_backfill_and_send_as_identity() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.gmail-test".to_string()));

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .and(header("authorization", "Bearer ya29.gmail-test"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "alice@example.test",
            "messagesTotal": 2,
            "threadsTotal": 2,
            "historyId": "1001"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/settings/sendAs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "sendAs": [
                {
                    "sendAsEmail": "alice@example.test",
                    "displayName": "Alice Example",
                    "signature": "<p>Best,<br>Alice</p>",
                    "isPrimary": true,
                    "isDefault": true
                },
                {
                    "sendAsEmail": "alice+billing@example.test",
                    "displayName": "Alice Billing",
                    "isPrimary": false,
                    "isDefault": false
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "SENT", "name": "SENT", "type": "system" },
                { "id": "DRAFT", "name": "DRAFT", "type": "system" },
                { "id": "TRASH", "name": "TRASH", "type": "system" },
                { "id": "SPAM", "name": "SPAM", "type": "system" },
                { "id": "STARRED", "name": "STARRED", "type": "system" },
                { "id": "UNREAD", "name": "UNREAD", "type": "system" },
                { "id": "CATEGORY_PERSONAL", "name": "CATEGORY_PERSONAL", "type": "system" },
                { "id": "Label_WorkClients", "name": "Work/Clients", "type": "user" }
            ]
        })))
        .mount(&server)
        .await;

    // Page 1 (no pageToken)
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .and(query_param("maxResults", "100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [
                { "id": "msg-1", "threadId": "thr-1" }
            ],
            "nextPageToken": "page-2",
            "resultSizeEstimate": 2
        })))
        .mount(&server)
        .await;

    // Page 2 (backfill)
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .and(query_param("pageToken", "page-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [
                { "id": "msg-2", "threadId": "thr-2" }
            ],
            "resultSizeEstimate": 1
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/msg-1"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg-1",
            "threadId": "thr-1",
            "labelIds": ["INBOX", "UNREAD", "STARRED", "Label_WorkClients"],
            "snippet": "Quarterly roadmap review",
            "internalDate": "1798189200000",
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    { "name": "From", "value": "Bob <bob@example.test>" },
                    { "name": "To", "value": "alice@example.test" },
                    { "name": "Subject", "value": "Q1 Roadmap" },
                    { "name": "Message-ID", "value": "<msg-1@example.test>" },
                    { "name": "Date", "value": "Thu, 24 Dec 2026 10:00:00 +0000" }
                ],
                "body": {
                    "size": 31,
                    "data": URL_SAFE_NO_PAD.encode("Quarterly roadmap review ready.")
                }
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/msg-2"))
        .and(query_param("format", "metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg-2",
            "threadId": "thr-2",
            "labelIds": ["Label_WorkClients"],
            "snippet": "Archived client note",
            "internalDate": "1798102800000",
            "payload": {
                "headers": [
                    { "name": "From", "value": "Carol <carol@example.test>" },
                    { "name": "To", "value": "alice@example.test" },
                    { "name": "Subject", "value": "Client Note" },
                    { "name": "Message-ID", "value": "<msg-2@example.test>" },
                    { "name": "Date", "value": "Wed, 23 Dec 2026 10:00:00 +0000" }
                ]
            }
        })))
        .mount(&server)
        .await;

    // Verify sendAs identity directly on driver
    let mut id_driver = GmailApiDriver::new(
        Arc::clone(&token),
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let identity = id_driver.verify_identity().await.expect("verify identity");
    assert_eq!(identity.primary_email, "alice@example.test");
    assert_eq!(identity.display_name, "Alice Example");
    assert_eq!(identity.aliases, vec!["alice+billing@example.test"]);

    // Drive initial sync + automatic backfill through AccountCoordinator
    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("sync_now");
    let events = wait_for_sync_idle(&dirty_rx, account.id).await;
    assert!(
        events.iter().any(|ev| matches!(
            ev,
            DirtyEvent::SyncStatusChanged {
                state: SyncState::Syncing { progress: Some(p) },
                ..
            } if p.total_messages == Some(1)
        )),
        "expected determinate SyncProgress events during initial sync"
    );

    // Wait briefly for background backfill to finish page 2 and clear backfill_page_token.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let acc = store.get_account(account.id).unwrap().unwrap();
        if matches!(
            acc.mail_sync_cursor,
            SyncCursor::Gmail {
                history_id: Some(ref hid),
                backfill_page_token: None
            } if hid == "1001"
        ) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "backfill did not complete; cursor={:?}",
            acc.mail_sync_cursor
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let collections = store.list_collections(account.id).expect("collections");
    let nested = collections
        .iter()
        .find(|c| c.remote_id == "Label_WorkClients")
        .expect("nested user label");
    assert_eq!(nested.kind, CollectionKind::GmailLabel);
    assert_eq!(nested.display_name, "Clients");
    assert_eq!(nested.path.parents, vec!["Work".to_string()]);
    assert_eq!(nested.path.delimiter, Some('/'));
    assert!(
        collections
            .iter()
            .any(|c| c.remote_id == GMAIL_ALL_MAIL_REMOTE_ID
                && c.system_role == Some(SystemRole::AllMail))
    );

    // msg-1 is in INBOX + STARRED + Label_WorkClients + ALL_MAIL
    let msg1_cols = store
        .list_message_collection_ids_by_remote(account.id, "msg-1")
        .expect("msg-1 collections");
    assert!(msg1_cols.len() >= 3, "expected multi-label membership");

    // msg-1 is active in Inbox; msg-2 (no INBOX label) is Done/Archived
    let inbox = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 50,
            cursor: None,
        })
        .expect("inbox");
    assert_eq!(inbox.items.len(), 1);
    assert_eq!(inbox.items[0].remote_thread_id.as_deref(), Some("thr-1"));
    assert_eq!(inbox.items[0].unread_count, 1);
    assert!(inbox.items[0].is_starred);

    let done = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::DoneOnly,
            limit: 50,
            cursor: None,
        })
        .expect("done");
    assert_eq!(done.items.len(), 1);
    assert_eq!(done.items[0].remote_thread_id.as_deref(), Some("thr-2"));

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn gmail_history_delta_sync_and_404_expired_history_recovery() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.delta".to_string()));

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "SENT", "name": "SENT", "type": "system" },
                { "id": "STARRED", "name": "STARRED", "type": "system" },
                { "id": "Label_Vip", "name": "VIP", "type": "user" }
            ]
        })))
        .mount(&server)
        .await;

    // Initial profile & messages
    let profile_calls = Arc::new(AtomicUsize::new(0));
    let profile_calls_clone = Arc::clone(&profile_calls);
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(move |_req: &Request| {
            let n = profile_calls_clone.fetch_add(1, Ordering::SeqCst);
            let hid = if n == 0 { "1001" } else { "2000" };
            ResponseTemplate::new(200).set_body_json(json!({
                "emailAddress": "alice@example.test",
                "messagesTotal": 2,
                "threadsTotal": 2,
                "historyId": hid
            }))
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [
                { "id": "m-keep", "threadId": "t-keep" },
                { "id": "m-del", "threadId": "t-del" }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m-keep"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "m-keep",
            "threadId": "t-keep",
            "labelIds": ["INBOX", "UNREAD"],
            "snippet": "Original unread",
            "raw": sample_rfc5322("a@example.test", "alice@example.test", "Keep Me", "<keep@example.test>", "body")
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m-del"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "m-del",
            "threadId": "t-del",
            "labelIds": ["INBOX"],
            "snippet": "Will vanish",
            "raw": sample_rfc5322("b@example.test", "alice@example.test", "Delete Me", "<del@example.test>", "bye")
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m-new"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "m-new",
            "threadId": "t-new",
            "labelIds": ["INBOX", "UNREAD"],
            "snippet": "Brand new arrival",
            "raw": sample_rfc5322("c@example.test", "alice@example.test", "New Arrival", "<new@example.test>", "fresh")
        })))
        .mount(&server)
        .await;

    // Delta history for 1001 -> 1050
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .and(query_param("startHistoryId", "1001"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "history": [
                {
                    "id": "1010",
                    "messagesAdded": [
                        { "message": { "id": "m-new", "threadId": "t-new" } }
                    ],
                    "messagesDeleted": [
                        { "message": { "id": "m-del", "threadId": "t-del" } }
                    ],
                    "labelsAdded": [
                        {
                            "message": {
                                "id": "m-keep",
                                "threadId": "t-keep",
                                "labelIds": ["STARRED", "Label_Vip"]
                            },
                            "labelIds": ["STARRED", "Label_Vip"]
                        }
                    ],
                    "labelsRemoved": [
                        {
                            "message": {
                                "id": "m-keep",
                                "threadId": "t-keep",
                                "labelIds": ["STARRED", "Label_Vip"]
                            },
                            "labelIds": ["INBOX", "UNREAD"]
                        }
                    ]
                }
            ],
            "historyId": "1050"
        })))
        .mount(&server)
        .await;

    // Expired historyId 1050 -> HTTP 404 forces clean recovery to historyId 2000
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .and(query_param("startHistoryId", "1050"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": { "code": 404, "message": "Requested entity was not found." }
        })))
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    // 1. Initial sync -> cursor 1001
    handle.sync_now().await.expect("initial sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;
    assert_eq!(
        store
            .get_account(account.id)
            .unwrap()
            .unwrap()
            .mail_sync_cursor,
        SyncCursor::Gmail {
            history_id: Some("1001".to_string()),
            backfill_page_token: None
        }
    );

    // 2. Incremental history.list sync -> cursor 1050
    handle.sync_now().await.expect("delta sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;
    assert_eq!(
        store
            .get_account(account.id)
            .unwrap()
            .unwrap()
            .mail_sync_cursor,
        SyncCursor::Gmail {
            history_id: Some("1050".to_string()),
            backfill_page_token: None
        }
    );
    let inbox = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 50,
            cursor: None,
        })
        .expect("inbox");
    assert_eq!(inbox.items.len(), 1);
    assert_eq!(inbox.items[0].remote_thread_id.as_deref(), Some("t-new"));

    let done = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::DoneOnly,
            limit: 50,
            cursor: None,
        })
        .expect("done");
    assert_eq!(done.items.len(), 1);
    assert_eq!(done.items[0].remote_thread_id.as_deref(), Some("t-keep"));
    assert_eq!(done.items[0].unread_count, 0);
    assert!(done.items[0].is_starred);
    assert!(
        store
            .find_message_id_by_remote(account.id, "m-del")
            .unwrap()
            .is_none(),
        "deleted message must be removed from store"
    );

    // 3. Expired historyId (404) -> clean fallback to profile historyId 2000
    handle.sync_now().await.expect("404 recovery sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;
    assert_eq!(
        store
            .get_account(account.id)
            .unwrap()
            .unwrap()
            .mail_sync_cursor,
        SyncCursor::Gmail {
            history_id: Some("2000".to_string()),
            backfill_page_token: None
        }
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn gmail_single_flight_401_refresh_and_429_retry_after_backoff() {
    let server = MockServer::start().await;
    let token_provider = Arc::new(SingleFlightTokenProvider::new("ya29.expired", "ya29.fresh"));

    // Reject expired token with 401
    Mock::given(method("GET"))
        .and(header("authorization", "Bearer ya29.expired"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": { "code": 401, "message": "Invalid Credentials" }
        })))
        .mount(&server)
        .await;

    // Profile succeeds on fresh token (and returns 429 once first to verify Retry-After backoff)
    let profile_hits = Arc::new(AtomicUsize::new(0));
    let profile_hits_clone = Arc::clone(&profile_hits);
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .and(header("authorization", "Bearer ya29.fresh"))
        .respond_with(move |_req: &Request| {
            let n = profile_hits_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "0")
                    .set_body_json(json!({
                        "error": { "code": 429, "message": "Rate Limit Exceeded" }
                    }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "emailAddress": "alice@example.test",
                    "historyId": "500"
                }))
            }
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .and(header("authorization", "Bearer ya29.fresh"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [{ "id": "INBOX", "name": "INBOX", "type": "system" }]
        })))
        .mount(&server)
        .await;

    let msg_stubs: Vec<Value> = (1..=6)
        .map(|i| json!({ "id": format!("m-{i}"), "threadId": format!("t-{i}") }))
        .collect();
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .and(header("authorization", "Bearer ya29.fresh"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": msg_stubs
        })))
        .mount(&server)
        .await;

    for i in 1..=6 {
        Mock::given(method("GET"))
            .and(path(format!("/gmail/v1/users/me/messages/m-{i}")))
            .and(header("authorization", "Bearer ya29.fresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": format!("m-{i}"),
                "threadId": format!("t-{i}"),
                "labelIds": ["INBOX"],
                "raw": sample_rfc5322(
                    "sender@example.test",
                    "alice@example.test",
                    &format!("Msg {i}"),
                    &format!("<m-{i}@example.test>"),
                    "ok"
                )
            })))
            .mount(&server)
            .await;
    }

    // Exercise concurrent 401 refresh directly via GmailApiClient first to prove single-flight
    let client = pigeon_connector::google_api::GmailApiClient::new(
        Arc::clone(&token_provider) as Arc<dyn BearerTokenProvider>,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("client");

    let mut handles = Vec::new();
    for i in 1..=6 {
        let c = client.clone();
        handles.push(tokio::spawn(async move {
            c.get_message_raw(&format!("m-{i}")).await
        }));
    }
    for h in handles {
        h.await
            .expect("join")
            .expect("message fetch succeeds after single-flight 401");
    }
    assert_eq!(
        token_provider.refresh_calls.load(Ordering::SeqCst),
        1,
        "concurrent 401s must coalesce into a single token refresh"
    );

    // Also verify 429 Retry-After succeeds
    let profile = client
        .get_profile()
        .await
        .expect("profile retries after 429");
    assert_eq!(profile.history_id, "500");
    assert_eq!(profile_hits.load(Ordering::SeqCst), 2);
}

struct RecordingResponder {
    calls: Arc<Mutex<Vec<(String, String, Value)>>>,
    status: u16,
    body: Value,
}

impl Respond for RecordingResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let method = request.method.to_string();
        let path = request.url.path().to_string();
        let json_body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        if let Ok(mut guard) = self.calls.try_lock() {
            guard.push((method, path, json_body));
        }
        ResponseTemplate::new(self.status).set_body_json(self.body.clone())
    }
}

#[tokio::test]
async fn gmail_outbox_mutations_send_with_thread_id_and_delete_403_fallback() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.mut".to_string()));
    let recorded = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "alice@example.test",
            "historyId": "900"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "SENT", "name": "SENT", "type": "system" },
                { "id": "DRAFT", "name": "DRAFT", "type": "system" },
                { "id": "TRASH", "name": "TRASH", "type": "system" },
                { "id": "SPAM", "name": "SPAM", "type": "system" },
                { "id": "STARRED", "name": "STARRED", "type": "system" }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [{ "id": "gm-1", "threadId": "gt-1" }]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/gm-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gm-1",
            "threadId": "gt-1",
            "labelIds": ["INBOX", "UNREAD"],
            "raw": sample_rfc5322("bob@example.test", "alice@example.test", "Hello", "<gm1@example.test>", "hi")
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/batchModify"))
        .respond_with(RecordingResponder {
            calls: Arc::clone(&recorded),
            status: 204,
            body: Value::Null,
        })
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/gm-1/modify"))
        .respond_with(RecordingResponder {
            calls: Arc::clone(&recorded),
            status: 200,
            body: json!({ "id": "gm-1" }),
        })
        .mount(&server)
        .await;

    // DELETE returns 403 insufficientPermissions (granular gmail.modify) -> must fall back to /trash!
    Mock::given(method("DELETE"))
        .and(path("/gmail/v1/users/me/messages/gm-1"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": {
                "code": 403,
                "message": "Request had insufficient authentication scopes.",
                "errors": [{ "reason": "insufficientPermissions" }]
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/gm-1/trash"))
        .respond_with(RecordingResponder {
            calls: Arc::clone(&recorded),
            status: 200,
            body: json!({ "id": "gm-1" }),
        })
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/drafts"))
        .respond_with(RecordingResponder {
            calls: Arc::clone(&recorded),
            status: 200,
            body: json!({ "id": "draft-1", "message": { "id": "dm-1", "threadId": "gt-1" } }),
        })
        .mount(&server)
        .await;

    Mock::given(method("DELETE"))
        .and(path("/gmail/v1/users/me/drafts/draft-1"))
        .respond_with(RecordingResponder {
            calls: Arc::clone(&recorded),
            status: 204,
            body: Value::Null,
        })
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/send"))
        .respond_with(RecordingResponder {
            calls: Arc::clone(&recorded),
            status: 200,
            body: json!({ "id": "sent-99", "threadId": "gt-1" }),
        })
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let inbox = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 10,
            cursor: None,
        })
        .expect("inbox");
    let thread_id = inbox.items[0].id;

    // 1. Done (Archive)
    store
        .mark_done_archive(account.id, thread_id)
        .expect("done");
    handle.flush_outbox().await.expect("flush");
    wait_for_empty_mail_outbox(&store, account.id).await;

    // 2. Reopen
    store
        .reopen_to_inbox(account.id, thread_id)
        .expect("reopen");
    handle.flush_outbox().await.expect("flush");
    wait_for_empty_mail_outbox(&store, account.id).await;

    // 3. Mark read + Star
    store
        .set_unread(account.id, thread_id, false)
        .expect("read");
    store
        .set_starred(account.id, thread_id, true)
        .expect("star");
    handle.flush_outbox().await.expect("flush");
    wait_for_empty_mail_outbox(&store, account.id).await;

    // 4. Draft create + delete
    let raw_draft = store
        .blobs()
        .write_raw_eml(
            account.id,
            b"From: alice@example.test\r\nTo: bob@example.test\r\nSubject: Re: Hello\r\n\r\nDraft",
        )
        .expect("blob");
    let draft = store
        .save_draft(DraftSaveRequest {
            account_id: account.id,
            draft_message_id: None,
            thread_id: Some(thread_id),
            remote_draft_id: None,
            from: EmailAddress::new(Some("Alice"), "alice@example.test"),
            to: vec![EmailAddress::new(None::<String>, "bob@example.test")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Re: Hello".to_string(),
            snippet: "Draft".to_string(),
            raw_eml_relpath: raw_draft.relpath,
            now: Utc::now(),
        })
        .expect("save draft");
    handle.flush_outbox().await.expect("flush draft");
    wait_for_empty_mail_outbox(&store, account.id).await;

    store
        .delete_draft(account.id, draft.draft_message_id, None)
        .expect("delete draft");
    handle.flush_outbox().await.expect("flush delete draft");
    wait_for_empty_mail_outbox(&store, account.id).await;

    // 5. Send reply with threadId
    let raw_reply = store
        .blobs()
        .write_raw_eml(account.id, b"From: alice@example.test\r\nTo: bob@example.test\r\nSubject: Re: Hello\r\n\r\nReply body")
        .expect("blob");
    store
        .enqueue_send_with_hold(SendHoldRequest {
            account_id: account.id,
            thread_id: Some(thread_id),
            from: EmailAddress::new(Some("Alice"), "alice@example.test"),
            to: vec![EmailAddress::new(None::<String>, "bob@example.test")],
            subject: "Re: Hello".to_string(),
            snippet: "Reply body".to_string(),
            rfc_message_id: "<reply-1@example.test>".to_string(),
            raw_eml_relpath: raw_reply.relpath,
            associated_remote_draft_id: None,
            hold_duration_secs: 0,
            now: Utc::now(),
        })
        .expect("enqueue send");
    handle.flush_outbox().await.expect("flush send");
    wait_for_empty_mail_outbox(&store, account.id).await;

    // 6. Trash + DeleteForever (403 fallback to /messages/gm-1/trash)
    store.move_to_trash(account.id, thread_id).expect("trash");
    handle.flush_outbox().await.expect("flush trash");
    wait_for_empty_mail_outbox(&store, account.id).await;

    store
        .delete_thread_forever(account.id, thread_id)
        .expect("delete forever");
    handle.flush_outbox().await.expect("flush delete forever");
    wait_for_empty_mail_outbox(&store, account.id).await;

    let calls = recorded.lock().await;
    assert!(calls.iter().any(|(m, p, b)| {
        m == "POST"
            && p == "/gmail/v1/users/me/messages/batchModify"
            && b["ids"] == json!(["gm-1"])
            && b["removeLabelIds"] == json!(["INBOX"])
    }));
    assert!(calls.iter().any(|(m, p, b)| {
        m == "POST"
            && p == "/gmail/v1/users/me/messages/batchModify"
            && b["ids"] == json!(["gm-1"])
            && b["addLabelIds"] == json!(["INBOX"])
    }));
    assert!(calls.iter().any(|(m, p, b)| {
        m == "POST"
            && p == "/gmail/v1/users/me/messages/gm-1/modify"
            && b["removeLabelIds"] == json!(["UNREAD"])
    }));
    assert!(calls.iter().any(|(m, p, b)| {
        m == "POST"
            && p == "/gmail/v1/users/me/messages/gm-1/modify"
            && b["addLabelIds"] == json!(["STARRED"])
    }));
    assert!(calls.iter().any(|(m, p, b)| {
        m == "POST" && p == "/gmail/v1/users/me/messages/send" && b["threadId"] == json!("gt-1")
    }));
    assert!(
        calls
            .iter()
            .any(|(m, p, _)| { m == "DELETE" && p == "/gmail/v1/users/me/drafts/draft-1" })
    );
    assert!(
        calls
            .iter()
            .any(|(m, p, _)| { m == "POST" && p == "/gmail/v1/users/me/messages/gm-1/trash" })
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn gmail_remote_search_fetches_and_ingests_missing_matches() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.search".to_string()));

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .and(query_param(
            "q",
            "from:billing@example.test is:unread invoice",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [{ "id": "search-hit-1", "threadId": "search-thr-1" }]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/search-hit-1"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "search-hit-1",
            "threadId": "search-thr-1",
            "labelIds": ["INBOX", "UNREAD"],
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    { "name": "From", "value": "billing@example.test" },
                    { "name": "To", "value": "alice@example.test" },
                    { "name": "Subject", "value": "December Invoice" },
                    { "name": "Message-ID", "value": "<inv-1@example.test>" },
                    { "name": "Date", "value": "Thu, 24 Dec 2026 10:00:00 +0000" }
                ],
                "body": {
                    "size": 25,
                    "data": URL_SAFE_NO_PAD.encode("Your invoice is attached.")
                }
            }
        })))
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, _dirty_rx) = async_channel::bounded(64);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    let threads = handle
        .search_remote_threads(
            RemoteSearchQuery {
                from: vec!["billing@example.test".to_string()],
                to: Vec::new(),
                text: vec!["invoice".to_string()],
                is_unread: Some(true),
                is_starred: None,
            },
            25,
        )
        .await
        .expect("remote search");
    assert_eq!(threads.len(), 1);
    let summary = store
        .get_thread_summary(threads[0])
        .expect("get thread")
        .expect("thread ingested");
    assert_eq!(summary.subject, "December Invoice");

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn gcal_calendar_list_readonly_enforcement_sync_token_delta_and_410_recovery() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.gcal".to_string()));

    Mock::given(method("GET"))
        .and(path("/users/me/calendarList"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [
                {
                    "id": "alice@example.test",
                    "summary": "Alice Primary",
                    "backgroundColor": "#4285f4",
                    "timeZone": "UTC",
                    "accessRole": "owner",
                    "primary": true,
                    "selected": true,
                    "defaultReminders": [{ "method": "popup", "minutes": 10 }]
                },
                {
                    "id": "holidays@group.calendar.google.com",
                    "summary": "Holidays",
                    "backgroundColor": "#0b8043",
                    "timeZone": "UTC",
                    "accessRole": "reader",
                    "primary": false,
                    "selected": true
                }
            ]
        })))
        .mount(&server)
        .await;

    // Initial full sync (no syncToken) for primary calendar
    let initial_calls = Arc::new(AtomicUsize::new(0));
    let initial_calls_clone = Arc::clone(&initial_calls);
    Mock::given(method("GET"))
        .and(path("/calendars/alice%40example.test/events"))
        .and(query_param("singleEvents", "false"))
        .respond_with(move |_req: &Request| {
            let n = initial_calls_clone.fetch_add(1, Ordering::SeqCst);
            let next_sync = if n == 0 { "sync-1" } else { "sync-3" };
            ResponseTemplate::new(200).set_body_json(json!({
                "timeZone": "UTC",
                "nextSyncToken": next_sync,
                "items": [
                    {
                        "id": "ev-standup",
                        "etag": "\"etag-1\"",
                        "status": "confirmed",
                        "summary": "Weekly Standup",
                        "description": "Engineering sync",
                        "location": "Room 4B",
                        "hangoutLink": "https://meet.google.com/abc-defg-hij",
                        "start": { "dateTime": "2026-12-28T09:00:00Z", "timeZone": "UTC" },
                        "end": { "dateTime": "2026-12-28T09:30:00Z", "timeZone": "UTC" },
                        "recurrence": ["RRULE:FREQ=WEEKLY;COUNT=4"],
                        "iCalUID": "standup-uid@google.com",
                        "sequence": 1,
                        "organizer": { "email": "lead@example.test", "displayName": "Team Lead" },
                        "attendees": [
                            { "email": "alice@example.test", "self": true, "responseStatus": "needsAction" }
                        ],
                        "reminders": {
                            "useDefault": false,
                            "overrides": [{ "method": "popup", "minutes": 15 }]
                        }
                    },
                    {
                        "id": "ev-temp",
                        "etag": "\"etag-temp\"",
                        "status": "confirmed",
                        "summary": "Temporary Meeting",
                        "start": { "dateTime": "2026-12-29T14:00:00Z" },
                        "end": { "dateTime": "2026-12-29T15:00:00Z" },
                        "iCalUID": "temp-uid@google.com"
                    }
                ]
            }))
        })
        .mount(&server)
        .await;

    // Delta sync for syncToken=sync-1: update standup + cancel temp
    Mock::given(method("GET"))
        .and(path("/calendars/alice%40example.test/events"))
        .and(query_param("syncToken", "sync-1"))
        .and(query_param("showDeleted", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "timeZone": "UTC",
            "nextSyncToken": "sync-2",
            "items": [
                {
                    "id": "ev-standup",
                    "etag": "\"etag-2\"",
                    "status": "confirmed",
                    "summary": "Weekly Standup (Updated)",
                    "hangoutLink": "https://meet.google.com/abc-defg-hij",
                    "start": { "dateTime": "2026-12-28T09:00:00Z", "timeZone": "UTC" },
                    "end": { "dateTime": "2026-12-28T09:30:00Z", "timeZone": "UTC" },
                    "recurrence": ["RRULE:FREQ=WEEKLY;COUNT=4"],
                    "iCalUID": "standup-uid@google.com",
                    "sequence": 2
                },
                {
                    "id": "ev-temp",
                    "status": "cancelled",
                    "iCalUID": "temp-uid@google.com"
                }
            ]
        })))
        .mount(&server)
        .await;

    // Expired syncToken=sync-2 -> HTTP 410 Gone
    Mock::given(method("GET"))
        .and(path("/calendars/alice%40example.test/events"))
        .and(query_param("syncToken", "sync-2"))
        .respond_with(ResponseTemplate::new(410).set_body_json(json!({
            "error": { "code": 410, "message": "Sync token is no longer valid, a full sync is required." }
        })))
        .mount(&server)
        .await;

    // Holidays read-only calendar
    Mock::given(method("GET"))
        .and(path(
            "/calendars/holidays%40group.calendar.google.com/events",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "timeZone": "UTC",
            "nextSyncToken": "hol-1",
            "items": [
                {
                    "id": "ev-newyear",
                    "status": "confirmed",
                    "summary": "New Year's Day",
                    "start": { "date": "2027-01-01" },
                    "end": { "date": "2027-01-02" },
                    "iCalUID": "ny-2027@google.com"
                }
            ]
        })))
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let cal_adapter = Arc::new(PimStoreCalendarAdapter::new(store.clone()));
    let gcal = GoogleCalendarConnector::new(
        token,
        GoogleCalendarApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
        account.id,
        "alice@example.test",
    )
    .expect("gcal connector");

    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: None,
            calendar: Some(CoordinatorCalendar {
                connector: Box::new(gcal),
                store: cal_adapter,
            }),
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    // 1. Initial sync
    handle.sync_now().await.expect("initial cal sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let calendars = store.list_calendars(Some(account.id)).expect("calendars");
    assert_eq!(calendars.len(), 2);
    let primary = calendars
        .iter()
        .find(|c| c.remote_id_or_href == "alice@example.test")
        .expect("primary cal");
    let readonly = calendars
        .iter()
        .find(|c| c.remote_id_or_href == "holidays@group.calendar.google.com")
        .expect("readonly cal");
    assert!(primary.is_writable);
    assert_eq!(primary.color_hex, 0x4285f4);
    assert_eq!(primary.sync_token_or_ctag.as_deref(), Some("sync-1"));
    assert!(!readonly.is_writable);

    // Verify StoreError::ReadOnlyCalendar enforcement on reader calendar
    let ro_err = store
        .change_calendar_series(
            CalendarSeriesKey {
                account_id: account.id,
                calendar_id: readonly.id,
                ical_uid: "ny-2027@google.com".to_string(),
            },
            OccurrenceWindow {
                start: Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap(),
                end: Utc.with_ymd_and_hms(2027, 2, 1, 0, 0, 0).unwrap(),
                display_tz: pigeon_core::ical::Tz::UTC,
            },
            Ok,
        )
        .expect_err("reader calendar must reject edits");
    assert!(matches!(ro_err, StoreError::ReadOnlyCalendar));

    // Verify RRULE expansion (4 occurrences), Google Meet URL, and VALARM
    let standup = store
        .get_calendar_event_by_remote(primary.id, "ev-standup")
        .expect("get standup")
        .expect("standup exists");
    assert_eq!(
        standup.conference_url.as_deref(),
        Some("https://meet.google.com/abc-defg-hij")
    );
    let raw_ics = store
        .blobs()
        .read_ics(standup.raw_ics_relpath.as_deref().expect("ics blob"), None)
        .expect("read synthesized ics");
    let alarms = read_event_alarms(&raw_ics).expect("read alarms");
    assert_eq!(alarms.len(), 1);
    assert_eq!(alarms[0].triggers.len(), 1);

    let occs = store
        .list_calendar_occurrences(&CalendarRangeQuery {
            window_start: Utc.with_ymd_and_hms(2026, 12, 27, 0, 0, 0).unwrap(),
            window_end: Utc.with_ymd_and_hms(2027, 2, 1, 0, 0, 0).unwrap(),
            visible_only: true,
        })
        .expect("occurrences");
    let standup_occs: Vec<_> = occs
        .iter()
        .filter(|o| o.ical_uid == "standup-uid@google.com")
        .collect();
    assert_eq!(standup_occs.len(), 4);

    // 2. Delta sync (syncToken=sync-1): update standup + cancel ev-temp
    handle.sync_now().await.expect("delta cal sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;
    let updated_primary = store.get_calendar(primary.id).unwrap().unwrap();
    assert_eq!(
        updated_primary.sync_token_or_ctag.as_deref(),
        Some("sync-2")
    );
    let updated_standup = store
        .get_calendar_event_by_remote(primary.id, "ev-standup")
        .unwrap()
        .unwrap();
    assert_eq!(updated_standup.summary, "Weekly Standup (Updated)");
    assert!(
        store
            .get_calendar_event_by_remote(primary.id, "ev-temp")
            .unwrap()
            .is_none(),
        "cancelled event tombstone must remove event from store"
    );

    // 3. 410 Gone syncToken recovery -> sync-3
    handle.sync_now().await.expect("410 recovery sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;
    let recovered_primary = store.get_calendar(primary.id).unwrap().unwrap();
    assert_eq!(
        recovered_primary.sync_token_or_ctag.as_deref(),
        Some("sync-3")
    );
    assert_eq!(initial_calls.load(Ordering::SeqCst), 2);

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn gcal_native_crud_and_attendee_rsvp_patch() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.gcal-mut".to_string()));
    let recorded = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));

    Mock::given(method("GET"))
        .and(path("/users/me/calendarList"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [{
                "id": "alice@example.test",
                "summary": "Primary",
                "timeZone": "UTC",
                "accessRole": "owner",
                "primary": true
            }]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/calendars/alice%40example.test/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "timeZone": "UTC",
            "nextSyncToken": "tok-1",
            "items": [{
                "id": "ev-invite",
                "etag": "\"inv-etag-1\"",
                "status": "confirmed",
                "summary": "Design Review",
                "start": { "dateTime": "2026-12-28T15:00:00Z" },
                "end": { "dateTime": "2026-12-28T16:00:00Z" },
                "iCalUID": "design-review@google.com",
                "organizer": { "email": "lead@example.test" },
                "attendees": [
                    { "email": "lead@example.test", "organizer": true, "responseStatus": "accepted" },
                    { "email": "alice@example.test", "self": true, "responseStatus": "needsAction" }
                ]
            }]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/calendars/alice%40example.test/events/ev-invite"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "ev-invite",
            "etag": "\"inv-etag-1\"",
            "status": "confirmed",
            "summary": "Design Review",
            "attendees": [
                { "email": "lead@example.test", "organizer": true, "responseStatus": "accepted" },
                { "email": "alice@example.test", "self": true, "responseStatus": "needsAction" }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("PATCH"))
        .and(path("/calendars/alice%40example.test/events/ev-invite"))
        .and(query_param("sendUpdates", "all"))
        .respond_with(RecordingResponder {
            calls: Arc::clone(&recorded),
            status: 200,
            body: json!({ "id": "ev-invite", "etag": "\"inv-etag-2\"" }),
        })
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/calendars/alice%40example.test/events"))
        .and(query_param("sendUpdates", "all"))
        .and(query_param("conferenceDataVersion", "1"))
        .respond_with(RecordingResponder {
            calls: Arc::clone(&recorded),
            status: 200,
            body: json!({ "id": "ev-created-1", "etag": "\"created-etag-1\"" }),
        })
        .mount(&server)
        .await;

    Mock::given(method("DELETE"))
        .and(path("/calendars/alice%40example.test/events/ev-created-1"))
        .and(query_param("sendUpdates", "all"))
        .respond_with(RecordingResponder {
            calls: Arc::clone(&recorded),
            status: 204,
            body: Value::Null,
        })
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let cal_adapter = Arc::new(PimStoreCalendarAdapter::new(store.clone()));
    let gcal = GoogleCalendarConnector::new(
        token,
        GoogleCalendarApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
        account.id,
        "alice@example.test",
    )
    .expect("gcal");

    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: None,
            calendar: Some(CoordinatorCalendar {
                connector: Box::new(gcal),
                store: cal_adapter,
            }),
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let primary = store
        .list_calendars(Some(account.id))
        .unwrap()
        .into_iter()
        .next()
        .expect("primary");
    let invite_ev = store
        .get_calendar_event_by_remote(primary.id, "ev-invite")
        .unwrap()
        .expect("invite event");

    // 1. Native Attendee RSVP PATCH
    store
        .enqueue_calendar_rsvp(CalendarRsvpRequest {
            account_id: account.id,
            calendar_id: primary.id,
            event_id: invite_ev.id,
            ical_uid: invite_ev.ical_uid.clone(),
            sequence: invite_ev.sequence,
            scope: RecurrenceScope::EntireSeries,
            response: RsvpStatus::Accepted,
            comment: Some("See you there".to_string()),
            source_message_id: None,
        })
        .expect("enqueue rsvp");
    handle.flush_outbox().await.expect("flush rsvp");
    wait_for_empty_calendar_outbox(&store, account.id).await;

    // Verify no duplicate SMTP iMIP mail was queued (Google handles notifications server-side).
    assert!(
        store
            .list_pending_mail_outbox(account.id)
            .unwrap()
            .is_empty()
    );

    // 2. Create event + Delete event
    let window = OccurrenceWindow {
        start: Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap(),
        end: Utc.with_ymd_and_hms(2027, 2, 1, 0, 0, 0).unwrap(),
        display_tz: pigeon_core::ical::Tz::UTC,
    };
    let new_ev_id = EventId::new_v7();
    let new_event = CalendarEvent {
        id: new_ev_id,
        calendar_id: primary.id,
        account_id: account.id,
        remote_id_or_href: format!("local-ev-{new_ev_id}"),
        remote_etag: None,
        ical_uid: "created-uid@example.test".to_string(),
        recurrence_id_utc: None,
        sequence: 0,
        summary: "Coffee Chat".to_string(),
        description: "Catch up".to_string(),
        location: Some("Cafe".to_string()),
        conference_url: None,
        start_utc: Utc.with_ymd_and_hms(2026, 12, 30, 10, 0, 0).unwrap(),
        end_utc: Utc.with_ymd_and_hms(2026, 12, 30, 10, 30, 0).unwrap(),
        timezone_iana: "UTC".to_string(),
        is_all_day: false,
        all_day_start_date: None,
        all_day_end_date: None,
        rrule: None,
        rdates_utc: Vec::new(),
        exdates_utc: Vec::new(),
        status: EventStatus::Confirmed,
        organizer: Some(EmailAddress::new(Some("Alice"), "alice@example.test")),
        organizer_dtstamp_utc: None,
        self_rsvp: Some(RsvpStatus::Accepted),
        raw_ics_relpath: None,
    };
    store
        .change_calendar_series(
            CalendarSeriesKey {
                account_id: account.id,
                calendar_id: primary.id,
                ical_uid: new_event.ical_uid.clone(),
            },
            window,
            move |_| {
                Ok(EventSeries::from_members(vec![
                    pigeon_core::model::CalendarSeriesMember {
                        event: new_event,
                        attendees: Vec::new(),
                    },
                ]))
            },
        )
        .expect("create local event");
    handle.flush_outbox().await.expect("flush create");
    wait_for_empty_calendar_outbox(&store, account.id).await;

    let created = store
        .get_calendar_event_by_remote(primary.id, "ev-created-1")
        .unwrap()
        .expect("remote_id adopted from Google create receipt");
    assert_eq!(created.remote_etag.as_deref(), Some("\"created-etag-1\""));

    store
        .change_calendar_series(
            CalendarSeriesKey {
                account_id: account.id,
                calendar_id: primary.id,
                ical_uid: "created-uid@example.test".to_string(),
            },
            window,
            |_| Ok(EventSeries::from_members(Vec::new())),
        )
        .expect("delete local event");
    handle.flush_outbox().await.expect("flush delete");
    wait_for_empty_calendar_outbox(&store, account.id).await;

    let calls = recorded.lock().await;
    assert!(calls.iter().any(|(m, p, b)| {
        m == "PATCH"
            && p == "/calendars/alice%40example.test/events/ev-invite"
            && b["attendees"].as_array().is_some_and(|atts| {
                atts.iter().any(|a| {
                    a["email"] == "alice@example.test"
                        && a["responseStatus"] == "accepted"
                        && a["comment"] == "See you there"
                })
            })
    }));
    assert!(calls.iter().any(|(m, p, b)| {
        m == "POST"
            && p == "/calendars/alice%40example.test/events"
            && b["summary"] == "Coffee Chat"
    }));
    assert!(calls.iter().any(|(m, p, _)| {
        m == "DELETE" && p == "/calendars/alice%40example.test/events/ev-created-1"
    }));

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn verify_google_oauth_account_for_services_probes_rest_apis_for_all_three_modes() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.verify".to_string()));

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "alice@example.test",
            "historyId": "10"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "SENT", "name": "SENT", "type": "system" }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/calendar/v3/users/me/calendarList"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [
                { "id": "alice@example.test", "primary": true, "accessRole": "owner" },
                { "id": "team@group.calendar.google.com", "accessRole": "writer" }
            ]
        })))
        .mount(&server)
        .await;

    let gcal_base = format!("{}/calendar/v3", server.uri());

    let both = verify_google_oauth_account_for_services_with_endpoints(
        "alice@example.test",
        Some("Alice".to_string()),
        Arc::clone(&token),
        GoogleSignInServices::ALL,
        &server.uri(),
        &gcal_base,
        ProbeTimeouts::default(),
    )
    .await
    .expect("Mail + Calendar REST verify");
    assert_eq!(both.mailbox_count, 2);
    assert_eq!(both.calendar_count, Some(2));

    let mail_only = verify_google_oauth_account_for_services_with_endpoints(
        "alice@example.test",
        None,
        Arc::clone(&token),
        GoogleSignInServices::MAIL_ONLY,
        &server.uri(),
        &gcal_base,
        ProbeTimeouts::default(),
    )
    .await
    .expect("Mail-only REST verify");
    assert_eq!(mail_only.mailbox_count, 2);
    assert_eq!(mail_only.calendar_count, None);

    let cal_only = verify_google_oauth_account_for_services_with_endpoints(
        "alice@example.test",
        None,
        Arc::clone(&token),
        GoogleSignInServices::CALENDAR_ONLY,
        &server.uri(),
        &gcal_base,
        ProbeTimeouts::default(),
    )
    .await
    .expect("Calendar-only REST verify");
    assert_eq!(cal_only.mailbox_count, 0);
    assert_eq!(cal_only.calendar_count, Some(2));

    // Verify 403 maps to truthful ProbeFailure::HttpStatus(403)
    let forbidden_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": { "code": 403, "message": "Mail service not enabled" }
        })))
        .mount(&forbidden_server)
        .await;
    let err = verify_google_oauth_account_for_services_with_endpoints(
        "alice@example.test",
        None,
        token,
        GoogleSignInServices::MAIL_ONLY,
        &forbidden_server.uri(),
        &gcal_base,
        ProbeTimeouts::default(),
    )
    .await
    .expect_err("403 must fail");
    assert_eq!(err.service, ProbeService::Imap);
    assert_eq!(err.failure, ProbeFailure::HttpStatus(403));
}

#[tokio::test]
async fn coordinator_reconfigures_between_mail_only_calendar_only_and_both() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.reconf".to_string()));

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "alice@example.test",
            "historyId": "77"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [{ "id": "INBOX", "name": "INBOX", "type": "system" }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [{ "id": "m-rc", "threadId": "t-rc" }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m-rc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "m-rc",
            "threadId": "t-rc",
            "labelIds": ["INBOX"],
            "raw": sample_rfc5322("x@example.test", "alice@example.test", "Reconf", "<rc@example.test>", "hello")
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "history": [],
            "historyId": "77"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/users/me/calendarList"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [{
                "id": "alice@example.test",
                "summary": "Primary",
                "timeZone": "UTC",
                "accessRole": "owner",
                "primary": true
            }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/calendars/alice%40example.test/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "timeZone": "UTC",
            "nextSyncToken": "cal-tok-1",
            "items": [{
                "id": "ev-rc",
                "status": "confirmed",
                "summary": "Sync Event",
                "start": { "dateTime": "2026-12-28T10:00:00Z" },
                "end": { "dateTime": "2026-12-28T11:00:00Z" },
                "iCalUID": "rc-ev@google.com"
            }]
        })))
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);

    // Start in Mail-only mode
    let mail_driver = GmailApiDriver::new(
        Arc::clone(&token),
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("mail driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(mail_driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("mail-only sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;
    assert!(
        store
            .find_message_id_by_remote(account.id, "m-rc")
            .unwrap()
            .is_some()
    );
    assert!(store.list_calendars(Some(account.id)).unwrap().is_empty());

    // Live reconfigure to Mail + Calendar
    let mail_driver2 = GmailApiDriver::new(
        Arc::clone(&token),
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("mail driver 2");
    let gcal = GoogleCalendarConnector::new(
        token,
        GoogleCalendarApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
        account.id,
        "alice@example.test",
    )
    .expect("gcal");
    handle
        .reconfigure(CoordinatorConnection {
            driver: Some(Box::new(mail_driver2)),
            calendar: Some(CoordinatorCalendar {
                connector: Box::new(gcal),
                store: Arc::new(PimStoreCalendarAdapter::new(store.clone())),
            }),
            forgets_sync_cursor: false,
        })
        .await
        .expect("reconfigure to mail+calendar");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let calendars = store.list_calendars(Some(account.id)).unwrap();
    assert_eq!(calendars.len(), 1);
    assert!(
        store
            .get_calendar_event_by_remote(calendars[0].id, "ev-rc")
            .unwrap()
            .is_some()
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn gmail_send_does_not_retry_post_500_and_dedups_via_rfc822msgid_on_retry() {
    use pigeon_connector::driver::{AccountSyncDriver, RemoteMutation};

    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.send-dedup".to_string()));
    let send_hits = Arc::new(AtomicUsize::new(0));
    let send_hits_bg = Arc::clone(&send_hits);

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/send"))
        .respond_with(move |_req: &Request| {
            send_hits_bg.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(500).set_body_json(json!({
                "error": { "code": 500, "message": "Internal backend timeout after accept" }
            }))
        })
        .mount(&server)
        .await;

    let dedup_query_hits = Arc::new(AtomicUsize::new(0));
    let dedup_query_hits_bg = Arc::clone(&dedup_query_hits);
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .and(query_param("q", "rfc822msgid:dedup-123@pigeon.test"))
        .and(query_param("labelIds", "SENT"))
        .respond_with(move |_req: &Request| {
            dedup_query_hits_bg.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(json!({
                "messages": [{ "id": "sent-already-99", "threadId": "thr-already-99" }]
            }))
        })
        .mount(&server)
        .await;

    let mut driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");

    let mutation = RemoteMutation::SendMessage {
        associated_remote_draft_id: None,
        remote_thread_id: None,
        rfc_message_id: "<dedup-123@pigeon.test>".to_string(),
        raw_rfc5322: b"From: alice@example.test\r\nTo: bob@example.test\r\nMessage-ID: <dedup-123@pigeon.test>\r\nSubject: Hi\r\n\r\nBody".to_vec(),
        smtp_transmitted: false,
    };

    let first_err = driver
        .apply_mutation(&mutation)
        .await
        .expect_err("first POST 500 must fail immediately without HTTP auto-retry");
    assert!(first_err.is_transient(), "err={first_err:?}");
    assert_eq!(
        send_hits.load(Ordering::SeqCst),
        1,
        "non-idempotent POST /messages/send must never auto-retry on 500"
    );
    assert_eq!(dedup_query_hits.load(Ordering::SeqCst), 0);

    let receipt = driver
        .apply_mutation(&mutation)
        .await
        .expect("retry finds existing SENT message via rfc822msgid");
    assert_eq!(receipt.remote_id.as_deref(), Some("sent-already-99"));
    assert_eq!(receipt.remote_thread_id.as_deref(), Some("thr-already-99"));
    assert_eq!(
        send_hits.load(Ordering::SeqCst),
        1,
        "retry must not call POST /messages/send a second time when already in SENT"
    );
    assert_eq!(dedup_query_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn gmail_send_retry_fails_closed_when_rfc822msgid_lookup_errors() {
    use pigeon_connector::driver::{AccountSyncDriver, RemoteMutation};

    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> =
        Arc::new(StaticToken("ya29.send-dedup-err".to_string()));
    let send_hits = Arc::new(AtomicUsize::new(0));
    let send_hits_bg = Arc::clone(&send_hits);

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/send"))
        .respond_with(move |_req: &Request| {
            send_hits_bg.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "should-never-resend",
                "threadId": "thr-never"
            }))
        })
        .mount(&server)
        .await;

    let dedup_query_hits = Arc::new(AtomicUsize::new(0));
    let dedup_query_hits_bg = Arc::clone(&dedup_query_hits);
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .and(query_param("q", "rfc822msgid:fail-closed-456@pigeon.test"))
        .and(query_param("labelIds", "SENT"))
        .respond_with(move |_req: &Request| {
            dedup_query_hits_bg.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(503).set_body_json(json!({
                "error": { "code": 503, "message": "Backend unavailable during dedup lookup" }
            }))
        })
        .mount(&server)
        .await;

    let mut driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");

    let mutation = RemoteMutation::SendMessage {
        associated_remote_draft_id: None,
        remote_thread_id: None,
        rfc_message_id: "<fail-closed-456@pigeon.test>".to_string(),
        raw_rfc5322: b"From: alice@example.test\r\nTo: bob@example.test\r\nMessage-ID: <fail-closed-456@pigeon.test>\r\nSubject: Hi\r\n\r\nBody".to_vec(),
        smtp_transmitted: true,
    };

    let err = driver
        .apply_mutation(&mutation)
        .await
        .expect_err("transient dedup lookup failure must abort before re-POSTing send");
    assert!(err.is_transient(), "err={err:?}");
    assert!(dedup_query_hits.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        send_hits.load(Ordering::SeqCst),
        0,
        "must not re-POST /messages/send when rfc822msgid dedup lookup fails"
    );
}

#[tokio::test]
async fn gmail_format_full_decodes_euc_kr_and_html_meta_charsets() {
    use pigeon_connector::driver::AccountSyncDriver;
    use pigeon_core::model::{HydrationMode, RemoteMessageRef};

    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.kr".to_string()));

    let mut euc_kr_plain = Vec::new();
    euc_kr_plain.extend_from_slice(&[0xBE, 0xC8, 0xB3, 0xE7]);
    euc_kr_plain.extend_from_slice(b" Gmail ");
    euc_kr_plain.extend_from_slice(&[0xC7, 0xD1, 0xB1, 0xDB]);

    let mut html_meta_cp949 = Vec::new();
    html_meta_cp949.extend_from_slice(b"<html><head><meta charset=\"euc-kr\"></head><body>");
    html_meta_cp949.extend_from_slice(&[0x94, 0xEE, b' ', 0xC7, 0xD1, 0xB1, 0xDB]);
    html_meta_cp949.extend_from_slice(b"</body></html>");

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m-kr"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "m-kr",
            "threadId": "t-kr",
            "labelIds": ["INBOX"],
            "payload": {
                "mimeType": "multipart/alternative",
                "headers": [
                    { "name": "From", "value": "sender@example.test" },
                    { "name": "To", "value": "alice@example.test" },
                    { "name": "Subject", "value": "Korean Gmail" },
                    { "name": "Message-ID", "value": "<m-kr@example.test>" }
                ],
                "parts": [
                    {
                        "partId": "0",
                        "mimeType": "text/plain",
                        "headers": [
                            { "name": "Content-Type", "value": "text/plain; charset=\"EUC-KR\"" }
                        ],
                        "body": { "size": euc_kr_plain.len(), "data": URL_SAFE_NO_PAD.encode(&euc_kr_plain) }
                    },
                    {
                        "partId": "1",
                        "mimeType": "text/html",
                        "headers": [
                            { "name": "Content-Type", "value": "text/html; charset=iso-8859-1" }
                        ],
                        "body": { "size": html_meta_cp949.len(), "data": URL_SAFE_NO_PAD.encode(&html_meta_cp949) }
                    }
                ]
            }
        })))
        .mount(&server)
        .await;

    let mut driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");

    let payload = driver
        .hydrate_message(
            &RemoteMessageRef {
                remote_id: "m-kr".to_string(),
                remote_thread_id: None,
                collection_remote_id: None,
                imap_uid: None,
            },
            HydrationMode::FullRawMime,
        )
        .await
        .expect("hydrate");
    let parsed =
        pigeon_core::mime::parse_mime_message(payload.raw_rfc5322.as_deref().expect("eml"))
            .expect("parse");
    assert_eq!(parsed.text_plain.as_deref(), Some("안녕 Gmail 한글"));
    assert!(
        parsed
            .text_html
            .as_deref()
            .is_some_and(|h| h.contains("뷁 한글")),
        "html={:?}",
        parsed.text_html
    );
}

#[tokio::test]
async fn gmail_history_delta_uses_format_minimal_when_label_ids_omitted() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.min".to_string()));
    let minimal_calls = Arc::new(AtomicUsize::new(0));
    let minimal_calls_bg = Arc::clone(&minimal_calls);
    let raw_calls = Arc::new(AtomicUsize::new(0));
    let raw_calls_bg = Arc::clone(&raw_calls);

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "STARRED", "name": "STARRED", "type": "system" }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "alice@example.test",
            "historyId": "3000"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [{ "id": "m-min", "threadId": "t-min" }]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m-min"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "m-min",
            "threadId": "t-min",
            "labelIds": ["INBOX", "UNREAD"],
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    { "name": "From", "value": "a@example.test" },
                    { "name": "To", "value": "alice@example.test" },
                    { "name": "Subject", "value": "Minimal test" },
                    { "name": "Message-ID", "value": "<m-min@example.test>" }
                ],
                "body": { "size": 5, "data": URL_SAFE_NO_PAD.encode(b"hello") }
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m-min"))
        .and(query_param("format", "minimal"))
        .respond_with(move |_req: &Request| {
            minimal_calls_bg.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "m-min",
                "threadId": "t-min",
                "labelIds": ["INBOX", "STARRED"]
            }))
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m-min"))
        .and(query_param("format", "raw"))
        .respond_with(move |_req: &Request| {
            raw_calls_bg.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(500)
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .and(query_param("startHistoryId", "3000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "history": [{
                "id": "3005",
                "labelsAdded": [{
                    "message": { "id": "m-min", "threadId": "t-min" },
                    "labelIds": ["STARRED"]
                }],
                "labelsRemoved": [{
                    "message": { "id": "m-min", "threadId": "t-min" },
                    "labelIds": ["UNREAD"]
                }]
            }],
            "historyId": "3005"
        })))
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    handle.sync_now().await.expect("delta sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    assert_eq!(minimal_calls.load(Ordering::SeqCst), 1);
    assert_eq!(raw_calls.load(Ordering::SeqCst), 0);

    let threads = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 10,
            cursor: None,
        })
        .expect("threads");
    assert_eq!(threads.items.len(), 1);
    assert_eq!(threads.items[0].unread_count, 0);
    assert!(threads.items[0].is_starred);

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn gmail_initial_sync_paginates_up_to_recent_full_body_count_250() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.p250".to_string()));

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
            "historyId": "7000"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(|req: &Request| {
            let page_token = req
                .url
                .query_pairs()
                .find(|(k, _)| k == "pageToken")
                .map(|(_, v)| v.into_owned());
            let (range, next_token): (std::ops::Range<usize>, Option<&str>) =
                match page_token.as_deref() {
                    None => (1..101, Some("p2")),
                    Some("p2") => (101..201, Some("p3")),
                    Some("p3") => (201..251, Some("p4")),
                    Some("p4") => (251..253, None),
                    _ => (0..0, None),
                };
            let messages: Vec<Value> = range
                .map(|i| json!({ "id": format!("m-{i}"), "threadId": format!("t-{i}") }))
                .collect();
            let mut body = json!({ "messages": messages });
            if let Some(tok) = next_token {
                body["nextPageToken"] = json!(tok);
            }
            ResponseTemplate::new(200).set_body_json(body)
        })
        .mount(&server)
        .await;

    let full_count = Arc::new(AtomicUsize::new(0));
    let full_count_bg = Arc::clone(&full_count);
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex(
            r"^/gmail/v1/users/me/messages/m-\d+$",
        ))
        .respond_with(move |req: &Request| {
            let id = req.url.path().rsplit('/').next().unwrap_or("m-0");
            let format = req
                .url
                .query_pairs()
                .find(|(k, _)| k == "format")
                .map(|(_, v)| v.into_owned());
            if format.as_deref() == Some("full") {
                full_count_bg.fetch_add(1, Ordering::SeqCst);
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "id": id,
                "threadId": format!("t-{}", id.trim_start_matches("m-")),
                "labelIds": ["INBOX"],
                "payload": {
                    "mimeType": "text/plain",
                    "headers": [
                        { "name": "From", "value": "sender@example.test" },
                        { "name": "To", "value": "alice@example.test" },
                        { "name": "Subject", "value": format!("Subj {id}") },
                        { "name": "Message-ID", "value": format!("<{id}@example.test>") }
                    ],
                    "body": { "size": 2, "data": URL_SAFE_NO_PAD.encode(b"ok") }
                }
            }))
        })
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(256);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config())
            .with_recent_full_body_count(250),
    )
    .expect("driver");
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
            backfill_pause: Duration::from_secs(60),
            ..fast_coordinator_config()
        },
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    assert_eq!(
        full_count.load(Ordering::SeqCst),
        250,
        "initial sync must paginate and hydrate all 250 recent_full_body_count messages"
    );
    assert_eq!(
        store
            .get_account(account.id)
            .unwrap()
            .unwrap()
            .mail_sync_cursor,
        SyncCursor::Gmail {
            history_id: Some("7000".to_string()),
            backfill_page_token: Some("p4".to_string()),
        }
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn gmail_fetch_attachment_refreshes_stale_attachment_id_on_404() {
    use pigeon_connector::driver::{AccountSyncDriver, RemoteAttachmentRef};
    use pigeon_core::model::{HydrationMode, RemoteMessageRef};

    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.att".to_string()));
    let pdf_bytes = b"%PDF-1.7 refreshed attachment bytes".to_vec();
    let full_calls = Arc::new(AtomicUsize::new(0));
    let full_calls_bg = Arc::clone(&full_calls);

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m-att"))
        .and(query_param("format", "full"))
        .respond_with(move |_req: &Request| {
            let n = full_calls_bg.fetch_add(1, Ordering::SeqCst);
            let att_id = if n == 0 {
                "ANGjdJ-stale-v1"
            } else {
                "ANGjdJ-fresh-v2"
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "m-att",
                "threadId": "t-att",
                "labelIds": ["INBOX"],
                "payload": {
                    "mimeType": "multipart/mixed",
                    "headers": [
                        { "name": "From", "value": "a@example.test" },
                        { "name": "To", "value": "alice@example.test" },
                        { "name": "Subject", "value": "Volatile Att" },
                        { "name": "Message-ID", "value": "<m-att@example.test>" }
                    ],
                    "parts": [
                        {
                            "partId": "0",
                            "mimeType": "text/plain",
                            "body": { "size": 4, "data": URL_SAFE_NO_PAD.encode(b"body") }
                        },
                        {
                            "partId": "1",
                            "mimeType": "application/pdf",
                            "filename": "invoice.pdf",
                            "body": { "size": 35, "attachmentId": att_id }
                        }
                    ]
                }
            }))
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(
            "/gmail/v1/users/me/messages/m-att/attachments/ANGjdJ-stale-v1",
        ))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": { "code": 404, "message": "Attachment not found" }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(
            "/gmail/v1/users/me/messages/m-att/attachments/ANGjdJ-fresh-v2",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "size": pdf_bytes.len(),
            "data": URL_SAFE_NO_PAD.encode(&pdf_bytes)
        })))
        .mount(&server)
        .await;

    let mut driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");

    let payload = driver
        .hydrate_message(
            &RemoteMessageRef {
                remote_id: "m-att".to_string(),
                remote_thread_id: None,
                collection_remote_id: None,
                imap_uid: None,
            },
            HydrationMode::FullRawMime,
        )
        .await
        .expect("initial hydrate");
    assert_eq!(payload.deferred_attachments.len(), 1);
    let stale_meta = &payload.deferred_attachments[0];

    let fetched = driver
        .fetch_attachment(
            &RemoteMessageRef {
                remote_id: "m-att".to_string(),
                remote_thread_id: None,
                collection_remote_id: None,
                imap_uid: None,
            },
            &RemoteAttachmentRef {
                part_id: stale_meta.remote_part_id.clone(),
                filename: stale_meta.filename.clone(),
            },
        )
        .await
        .expect("fetch attachment refreshes stale token on 404");

    assert_eq!(fetched.bytes, pdf_bytes);
    assert!(fetched.remote_attachment_id.contains("ANGjdJ-fresh-v2"));
    assert_eq!(full_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn gcal_prunes_stale_caldav_calendars_and_encodes_hash_and_slash_ids() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.gcal-404".to_string()));

    let holiday_id = "ko.south_korea#holiday@group.v.calendar.google.com";
    let slash_id = "team/ops@group.calendar.google.com";

    Mock::given(method("GET"))
        .and(path("/users/me/calendarList"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [
                {
                    "id": "alice@example.test",
                    "summary": "Alice Primary",
                    "backgroundColor": "#4285f4",
                    "timeZone": "Asia/Seoul",
                    "accessRole": "owner",
                    "primary": true,
                    "selected": true
                },
                {
                    "id": holiday_id,
                    "summary": "Holidays in South Korea",
                    "backgroundColor": "#0b8043",
                    "timeZone": "Asia/Seoul",
                    "accessRole": "reader",
                    "primary": false,
                    "selected": true
                },
                {
                    "id": slash_id,
                    "summary": "Team Ops",
                    "backgroundColor": "#7986cb",
                    "timeZone": "UTC",
                    "accessRole": "reader",
                    "primary": false,
                    "selected": true
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/calendars/alice%40example.test/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "timeZone": "Asia/Seoul",
            "nextSyncToken": "primary-tok-1",
            "items": [
                {
                    "id": "ev-primary",
                    "status": "confirmed",
                    "summary": "Primary Event",
                    "start": { "dateTime": "2026-12-28T09:00:00Z" },
                    "end": { "dateTime": "2026-12-28T10:00:00Z" },
                    "iCalUID": "primary-ev@google.com"
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(
            "/calendars/ko.south_korea%23holiday%40group.v.calendar.google.com/events",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "timeZone": "Asia/Seoul",
            "nextSyncToken": "hol-tok-1",
            "items": [
                {
                    "id": "ev-seollal",
                    "status": "confirmed",
                    "summary": "New Year's Day",
                    "start": { "date": "2027-01-01" },
                    "end": { "date": "2027-01-02" },
                    "iCalUID": "seollal@google.com"
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(
            "/calendars/team%2Fops%40group.calendar.google.com/events",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "timeZone": "UTC",
            "nextSyncToken": "ops-tok-1",
            "items": [
                {
                    "id": "ev-ops",
                    "status": "confirmed",
                    "summary": "Ops Review",
                    "start": { "dateTime": "2026-12-29T02:00:00Z" },
                    "end": { "dateTime": "2026-12-29T03:00:00Z" },
                    "iCalUID": "ops-review@google.com"
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/calendars/cln2ssrfexample%40virtual/events"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": {
                "code": 404,
                "message": "Not Found",
                "errors": [{ "reason": "notFound", "message": "Not Found" }]
            }
        })))
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");

    let primary_cal_id = CalendarId::new_v7();
    let virtual_cal_id = CalendarId::new_v7();
    let legacy_href_cal_id = CalendarId::new_v7();
    let stale_ev_id = EventId::new_v7();
    store
        .apply_calendar_sync_batch(
            account.id,
            CalendarSyncBatch {
                calendars: vec![
                    Calendar {
                        id: primary_cal_id,
                        account_id: account.id,
                        remote_id_or_href: "alice@example.test".to_string(),
                        display_name: "Alice Primary".to_string(),
                        color_hex: 0x4285f4,
                        timezone_iana: "Asia/Seoul".to_string(),
                        is_primary: true,
                        is_writable: true,
                        is_visible: true,
                        sync_token_or_ctag: None,
                    },
                    Calendar {
                        id: virtual_cal_id,
                        account_id: account.id,
                        remote_id_or_href: "cln2ssrfexample@virtual".to_string(),
                        display_name: "Holidays in South Korea".to_string(),
                        color_hex: 0x0b8043,
                        timezone_iana: "Asia/Seoul".to_string(),
                        is_primary: false,
                        is_writable: false,
                        is_visible: true,
                        sync_token_or_ctag: None,
                    },
                    Calendar {
                        id: legacy_href_cal_id,
                        account_id: account.id,
                        remote_id_or_href: "/caldav/v2/user/events/".to_string(),
                        display_name: "Legacy CalDAV".to_string(),
                        color_hex: 0x4285f4,
                        timezone_iana: "UTC".to_string(),
                        is_primary: false,
                        is_writable: true,
                        is_visible: true,
                        sync_token_or_ctag: None,
                    },
                ],
                upserted_events: vec![IngestCalendarEvent {
                    event: CalendarEvent {
                        id: stale_ev_id,
                        calendar_id: virtual_cal_id,
                        account_id: account.id,
                        remote_id_or_href: "stale-virtual-ev".to_string(),
                        remote_etag: None,
                        ical_uid: "stale-virtual@google.com".to_string(),
                        recurrence_id_utc: None,
                        sequence: 0,
                        summary: "Stale CalDAV Holiday".to_string(),
                        description: String::new(),
                        location: None,
                        conference_url: None,
                        start_utc: Utc.with_ymd_and_hms(2026, 12, 25, 0, 0, 0).unwrap(),
                        end_utc: Utc.with_ymd_and_hms(2026, 12, 26, 0, 0, 0).unwrap(),
                        timezone_iana: "Asia/Seoul".to_string(),
                        is_all_day: true,
                        all_day_start_date: None,
                        all_day_end_date: None,
                        rrule: None,
                        rdates_utc: Vec::new(),
                        exdates_utc: Vec::new(),
                        status: EventStatus::Confirmed,
                        organizer: None,
                        organizer_dtstamp_utc: None,
                        self_rsvp: None,
                        raw_ics_relpath: None,
                    },
                    attendees: Vec::new(),
                    occurrences: Vec::new(),
                }],
                ..Default::default()
            },
        )
        .expect("seed stale caldav calendars");

    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let cal_adapter = Arc::new(PimStoreCalendarAdapter::new(store.clone()));
    let gcal = GoogleCalendarConnector::new(
        token,
        GoogleCalendarApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
        account.id,
        "alice@example.test",
    )
    .expect("gcal connector");

    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: None,
            calendar: Some(CoordinatorCalendar {
                connector: Box::new(gcal),
                store: cal_adapter,
            }),
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("sync now");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let calendars = store.list_calendars(Some(account.id)).expect("calendars");
    let remote_ids: Vec<&str> = calendars
        .iter()
        .map(|c| c.remote_id_or_href.as_str())
        .collect();
    assert_eq!(calendars.len(), 3, "stale caldav rows should be pruned");
    assert!(!remote_ids.contains(&"cln2ssrfexample@virtual"));
    assert!(!remote_ids.contains(&"/caldav/v2/user/events/"));
    assert!(remote_ids.contains(&holiday_id));
    assert!(remote_ids.contains(&slash_id));
    assert!(
        store
            .get_calendar_event(stale_ev_id)
            .expect("get stale ev")
            .is_none(),
        "events of pruned stale calendar should cascade delete"
    );

    let holiday_cal = calendars
        .iter()
        .find(|c| c.remote_id_or_href == holiday_id)
        .expect("holiday calendar synced");
    assert_eq!(holiday_cal.sync_token_or_ctag.as_deref(), Some("hol-tok-1"));
    assert!(
        store
            .get_calendar_event_by_remote(holiday_cal.id, "ev-seollal")
            .expect("holiday event lookup")
            .is_some()
    );

    let slash_cal = calendars
        .iter()
        .find(|c| c.remote_id_or_href == slash_id)
        .expect("slash calendar synced");
    assert!(
        store
            .get_calendar_event_by_remote(slash_cal.id, "ev-ops")
            .expect("slash event lookup")
            .is_some()
    );

    // Verify migrate_account_to_google_api drops CalDAV @virtual and unextractable /caldav/v2/user/ rows.
    let legacy_acc_id = AccountId::new_v7();
    store
        .upsert_account(&Account {
            id: legacy_acc_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: "bob@example.test".to_string(),
            display_name: "Bob".to_string(),
            accent_color_hex: 0x4285f4,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap(),
        })
        .expect("seed legacy bob");
    store
        .apply_calendar_sync_batch(
            legacy_acc_id,
            CalendarSyncBatch {
                calendars: vec![
                    Calendar {
                        id: CalendarId::new_v7(),
                        account_id: legacy_acc_id,
                        remote_id_or_href:
                            "https://apidata.googleusercontent.com/caldav/v2/bob%40example.test/events/"
                                .to_string(),
                        display_name: "Bob Primary".to_string(),
                        color_hex: 0x4285f4,
                        timezone_iana: "UTC".to_string(),
                        is_primary: true,
                        is_writable: true,
                        is_visible: true,
                        sync_token_or_ctag: Some("ctag-bob".to_string()),
                    },
                    Calendar {
                        id: CalendarId::new_v7(),
                        account_id: legacy_acc_id,
                        remote_id_or_href:
                            "https://apidata.googleusercontent.com/caldav/v2/cln2ssrfbob%40virtual/events/"
                                .to_string(),
                        display_name: "Bob Holidays".to_string(),
                        color_hex: 0x0b8043,
                        timezone_iana: "UTC".to_string(),
                        is_primary: false,
                        is_writable: false,
                        is_visible: true,
                        sync_token_or_ctag: Some("ctag-hol".to_string()),
                    },
                    Calendar {
                        id: CalendarId::new_v7(),
                        account_id: legacy_acc_id,
                        remote_id_or_href: "/caldav/v2/user/events/".to_string(),
                        display_name: "Bob User".to_string(),
                        color_hex: 0x4285f4,
                        timezone_iana: "UTC".to_string(),
                        is_primary: false,
                        is_writable: true,
                        is_visible: true,
                        sync_token_or_ctag: None,
                    },
                ],
                ..Default::default()
            },
        )
        .expect("seed bob caldav calendars");
    store
        .migrate_account_to_google_api(legacy_acc_id)
        .expect("migrate bob");
    let bob_cals = store
        .list_calendars(Some(legacy_acc_id))
        .expect("bob calendars");
    assert_eq!(bob_cals.len(), 1);
    assert_eq!(bob_cals[0].remote_id_or_href, "bob@example.test");
    assert_eq!(bob_cals[0].sync_token_or_ctag, None);

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn gcal_isolates_secondary_404_and_recovers_stale_sync_token_404() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.gcal-sec404".to_string()));

    let holiday_id = "ko.south_korea#holiday@group.v.calendar.google.com";
    let missing_secondary_id = "deleted-colleague@example.test";

    Mock::given(method("GET"))
        .and(path("/users/me/calendarList"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [
                {
                    "id": "alice@example.test",
                    "summary": "Alice Primary",
                    "backgroundColor": "#4285f4",
                    "timeZone": "UTC",
                    "accessRole": "owner",
                    "primary": true,
                    "selected": true
                },
                {
                    "id": missing_secondary_id,
                    "summary": "Deleted Colleague",
                    "backgroundColor": "#d50000",
                    "timeZone": "UTC",
                    "accessRole": "reader",
                    "primary": false,
                    "selected": true
                },
                {
                    "id": holiday_id,
                    "summary": "Holidays in South Korea",
                    "backgroundColor": "#0b8043",
                    "timeZone": "Asia/Seoul",
                    "accessRole": "reader",
                    "primary": false,
                    "selected": true
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/calendars/alice%40example.test/events"))
        .and(query_param("syncToken", "stale-tok-404"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": {
                "code": 404,
                "message": "Not Found",
                "errors": [{ "reason": "notFound", "message": "Not Found" }]
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/calendars/alice%40example.test/events"))
        .and(query_param("singleEvents", "false"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "timeZone": "UTC",
            "nextSyncToken": "fresh-primary-tok",
            "items": [
                {
                    "id": "ev-recovered",
                    "status": "confirmed",
                    "summary": "Recovered Primary Event",
                    "start": { "dateTime": "2026-12-28T11:00:00Z" },
                    "end": { "dateTime": "2026-12-28T12:00:00Z" },
                    "iCalUID": "recovered-primary@google.com"
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/calendars/deleted-colleague%40example.test/events"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": {
                "code": 404,
                "message": "Not Found",
                "errors": [{ "reason": "notFound", "message": "Not Found" }]
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(
            "/calendars/ko.south_korea%23holiday%40group.v.calendar.google.com/events",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "timeZone": "Asia/Seoul",
            "nextSyncToken": "hol-ok-tok",
            "items": [
                {
                    "id": "ev-holiday-ok",
                    "status": "confirmed",
                    "summary": "Independence Movement Day",
                    "start": { "date": "2027-03-01" },
                    "end": { "date": "2027-03-02" },
                    "iCalUID": "samiljeol@google.com"
                }
            ]
        })))
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    store
        .apply_calendar_sync_batch(
            account.id,
            CalendarSyncBatch {
                calendars: vec![Calendar {
                    id: CalendarId::new_v7(),
                    account_id: account.id,
                    remote_id_or_href: "alice@example.test".to_string(),
                    display_name: "Alice Primary".to_string(),
                    color_hex: 0x4285f4,
                    timezone_iana: "UTC".to_string(),
                    is_primary: true,
                    is_writable: true,
                    is_visible: true,
                    sync_token_or_ctag: Some("stale-tok-404".to_string()),
                }],
                ..Default::default()
            },
        )
        .expect("seed primary with stale sync token");

    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let cal_adapter = Arc::new(PimStoreCalendarAdapter::new(store.clone()));
    let gcal = GoogleCalendarConnector::new(
        token,
        GoogleCalendarApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
        account.id,
        "alice@example.test",
    )
    .expect("gcal connector");

    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: None,
            calendar: Some(CoordinatorCalendar {
                connector: Box::new(gcal),
                store: cal_adapter,
            }),
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("sync now");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let calendars = store.list_calendars(Some(account.id)).expect("calendars");
    let primary = calendars
        .iter()
        .find(|c| c.remote_id_or_href == "alice@example.test")
        .expect("primary");
    assert_eq!(
        primary.sync_token_or_ctag.as_deref(),
        Some("fresh-primary-tok")
    );
    assert!(
        store
            .get_calendar_event_by_remote(primary.id, "ev-recovered")
            .expect("recovered event")
            .is_some()
    );

    let holiday = calendars
        .iter()
        .find(|c| c.remote_id_or_href == holiday_id)
        .expect("holiday synced after secondary 404");
    assert_eq!(holiday.sync_token_or_ctag.as_deref(), Some("hol-ok-tok"));
    assert!(
        store
            .get_calendar_event_by_remote(holiday.id, "ev-holiday-ok")
            .expect("holiday event")
            .is_some()
    );

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn google_calendar_pruning_secondary_calendar_purges_queued_outbox_and_drains_cleanly() {
    let server = MockServer::start().await;
    let token = Arc::new(StaticToken("tok-prune-outbox".to_string()));
    let secondary_id = "team@group.calendar.google.com";

    let list_calls = Arc::new(AtomicUsize::new(0));
    let list_calls_for_mock = list_calls.clone();
    Mock::given(method("GET"))
        .and(path("/users/me/calendarList"))
        .respond_with(move |_req: &Request| {
            let call = list_calls_for_mock.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                ResponseTemplate::new(200).set_body_json(json!({
                    "items": [
                        {
                            "id": "alice@example.test",
                            "summary": "Alice Primary",
                            "primary": true,
                            "accessRole": "owner",
                            "timeZone": "UTC",
                            "backgroundColor": "#4285f4"
                        },
                        {
                            "id": secondary_id,
                            "summary": "Team Calendar",
                            "primary": false,
                            "accessRole": "writer",
                            "timeZone": "UTC",
                            "backgroundColor": "#0f9d58"
                        }
                    ]
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "items": [
                        {
                            "id": "alice@example.test",
                            "summary": "Alice Primary",
                            "primary": true,
                            "accessRole": "owner",
                            "timeZone": "UTC",
                            "backgroundColor": "#4285f4"
                        }
                    ]
                }))
            }
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/calendars/alice%40example.test/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "timeZone": "UTC",
            "nextSyncToken": "primary-tok-1",
            "items": [
                {
                    "id": "ev-primary-1",
                    "status": "confirmed",
                    "summary": "Primary Event",
                    "start": { "dateTime": "2026-06-01T10:00:00Z" },
                    "end": { "dateTime": "2026-06-01T11:00:00Z" },
                    "iCalUID": "primary-1@google.com"
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/calendars/team%40group.calendar.google.com/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "timeZone": "UTC",
            "nextSyncToken": "secondary-tok-1",
            "items": [
                {
                    "id": "ev-secondary-1",
                    "etag": "\"etag-sec-1\"",
                    "status": "confirmed",
                    "summary": "Team Sync",
                    "start": { "dateTime": "2026-06-02T14:00:00Z" },
                    "end": { "dateTime": "2026-06-02T15:00:00Z" },
                    "iCalUID": "secondary-1@google.com"
                }
            ]
        })))
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");

    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let cal_adapter = Arc::new(PimStoreCalendarAdapter::new(store.clone()));
    let gcal = GoogleCalendarConnector::new(
        token,
        GoogleCalendarApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
        account.id,
        "alice@example.test",
    )
    .expect("gcal connector");

    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: None,
            calendar: Some(CoordinatorCalendar {
                connector: Box::new(gcal),
                store: cal_adapter,
            }),
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let calendars = store.list_calendars(Some(account.id)).expect("calendars");
    let secondary = calendars
        .iter()
        .find(|c| c.remote_id_or_href == secondary_id)
        .expect("secondary calendar synced");
    let secondary_event = store
        .get_calendar_event_by_remote(secondary.id, "ev-secondary-1")
        .expect("query secondary event")
        .expect("secondary event synced");

    let start = Utc.with_ymd_and_hms(2026, 6, 2, 15, 0, 0).single().unwrap();
    let end = Utc.with_ymd_and_hms(2026, 6, 2, 16, 0, 0).single().unwrap();
    let window = OccurrenceWindow {
        start: Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).single().unwrap(),
        end: Utc.with_ymd_and_hms(2026, 7, 1, 0, 0, 0).single().unwrap(),
        display_tz: pigeon_core::ical::Tz::UTC,
    };
    let key = CalendarSeriesKey {
        account_id: account.id,
        calendar_id: secondary.id,
        ical_uid: secondary_event.ical_uid.clone(),
    };
    let edited_draft = EventDraft {
        summary: "Team Sync (Offline Edit)".to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: start,
        end_utc: end,
        is_all_day: false,
        rrule: None,
        guests: Vec::new(),
        timezone: pigeon_core::ical::Tz::UTC,
        self_address: EmailAddress::new(None::<String>, "alice@example.test"),
    };
    store
        .change_calendar_series(key, window, move |mut series| {
            series.edit_series(None, &edited_draft, start)?;
            Ok(series)
        })
        .expect("queue offline edit on secondary calendar");
    assert_eq!(
        store
            .list_pending_calendar_outbox(account.id)
            .expect("pending outbox")
            .len(),
        1
    );

    handle
        .sync_now()
        .await
        .expect("second sync prunes secondary");
    wait_for_sync_idle(&dirty_rx, account.id).await;
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain outbox cleanly");

    let remaining = store.list_calendars(Some(account.id)).expect("remaining");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].remote_id_or_href, "alice@example.test");
    assert!(
        store
            .list_pending_calendar_outbox(account.id)
            .expect("pending after prune")
            .is_empty()
    );
    assert!(
        store
            .get_calendar_event_by_remote(remaining[0].id, "ev-primary-1")
            .expect("primary event")
            .is_some()
    );

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn gmail_local_draft_trashed_before_flush_and_resynced_with_draft_trash_labels_stays_in_trash()
 {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.draft-trash".to_string()));
    let recorded = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));
    let sync_pass = Arc::new(AtomicUsize::new(0));

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "alice@example.test",
            "historyId": "200"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "SENT", "name": "SENT", "type": "system" },
                { "id": "DRAFT", "name": "DRAFT", "type": "system" },
                { "id": "TRASH", "name": "TRASH", "type": "system" },
                { "id": "SPAM", "name": "SPAM", "type": "system" }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [{ "id": "gm-existing-draft", "threadId": "gt-existing-draft" }]
        })))
        .mount(&server)
        .await;

    let existing_draft_raw = sample_rfc5322(
        "alice@example.test",
        "bob@example.test",
        "Existing Gmail Draft",
        "<existing-draft@example.test>",
        "Will be trashed via history delta",
    );
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/gm-existing-draft"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gm-existing-draft",
            "threadId": "gt-existing-draft",
            "labelIds": ["DRAFT"],
            "raw": existing_draft_raw
        })))
        .mount(&server)
        .await;

    let local_draft_raw = sample_rfc5322(
        "alice@example.test",
        "bob@example.test",
        "Local Unsynced Draft",
        "<local-draft@example.test>",
        "Trashed before upload",
    );
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/drafts"))
        .respond_with(RecordingResponder {
            calls: Arc::clone(&recorded),
            status: 200,
            body: json!({
                "id": "draft-remote-1",
                "message": { "id": "gm-local-draft-1", "threadId": "gt-local-draft-1" }
            }),
        })
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/gm-local-draft-1/trash"))
        .respond_with(RecordingResponder {
            calls: Arc::clone(&recorded),
            status: 200,
            body: json!({ "id": "gm-local-draft-1" }),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/gm-local-draft-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gm-local-draft-1",
            "threadId": "gt-local-draft-1",
            "labelIds": ["DRAFT", "TRASH"],
            "raw": local_draft_raw
        })))
        .mount(&server)
        .await;

    struct DraftHistoryResponder {
        pass: Arc<AtomicUsize>,
    }
    impl Respond for DraftHistoryResponder {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let n = self.pass.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(200).set_body_json(json!({
                    "historyId": "201",
                    "history": [
                        {
                            "messagesAdded": [
                                {
                                    "message": {
                                        "id": "gm-local-draft-1",
                                        "threadId": "gt-local-draft-1",
                                        "labelIds": ["DRAFT", "TRASH"]
                                    }
                                }
                            ]
                        },
                        {
                            "labelsAdded": [
                                {
                                    "message": {
                                        "id": "gm-existing-draft",
                                        "threadId": "gt-existing-draft"
                                    },
                                    "labelIds": ["TRASH"]
                                }
                            ]
                        }
                    ]
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "historyId": "202",
                    "history": [
                        {
                            "labelsAdded": [
                                {
                                    "message": {
                                        "id": "gm-local-draft-1",
                                        "threadId": "gt-local-draft-1",
                                        "labelIds": ["DRAFT", "TRASH"]
                                    },
                                    "labelIds": ["TRASH"]
                                }
                            ]
                        }
                    ]
                }))
            }
        }
    }

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(DraftHistoryResponder {
            pass: Arc::clone(&sync_pass),
        })
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let drafts_col = store
        .list_collections(account.id)
        .expect("collections")
        .into_iter()
        .find(|c| c.system_role == Some(SystemRole::Drafts))
        .expect("drafts collection")
        .id;
    assert_eq!(store.count_mailbox_folders().expect("counts").drafts, 1);

    let raw_local = store
        .blobs()
        .write_raw_eml(
            account.id,
            b"From: alice@example.test\r\nTo: bob@example.test\r\nSubject: Local Unsynced Draft\r\n\r\nTrashed before upload",
        )
        .expect("blob");
    let local_draft = store
        .save_draft(DraftSaveRequest {
            account_id: account.id,
            draft_message_id: None,
            thread_id: None,
            remote_draft_id: None,
            from: EmailAddress::new(Some("Alice"), "alice@example.test"),
            to: vec![EmailAddress::new(None::<String>, "bob@example.test")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Local Unsynced Draft".to_string(),
            snippet: "Trashed before upload".to_string(),
            raw_eml_relpath: raw_local.relpath,
            now: Utc::now(),
        })
        .expect("save local draft");
    store
        .move_to_trash(account.id, local_draft.thread_id)
        .expect("trash local draft before flush");

    assert_eq!(
        store
            .count_mailbox_folders()
            .expect("optimistic counts")
            .drafts,
        1
    );
    assert_eq!(
        store
            .count_mailbox_folders()
            .expect("optimistic counts")
            .trash,
        1
    );
    assert!(
        store
            .get_thread_summary(local_draft.thread_id)
            .expect("summary")
            .expect("exists")
            .in_trash_only
    );

    handle.flush_outbox().await.expect("flush draft then trash");
    wait_for_empty_mail_outbox(&store, account.id).await;

    let call_paths: Vec<(String, String)> = recorded
        .lock()
        .await
        .iter()
        .map(|(m, p, _)| (m.clone(), p.clone()))
        .collect();
    assert_eq!(
        call_paths,
        vec![
            ("POST".to_string(), "/gmail/v1/users/me/drafts".to_string()),
            (
                "POST".to_string(),
                "/gmail/v1/users/me/messages/gm-local-draft-1/trash".to_string()
            ),
        ]
    );

    handle.sync_now().await.expect("history sync 1");
    wait_for_sync_idle(&dirty_rx, account.id).await;
    handle.sync_now().await.expect("history sync 2");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    assert!(
        store
            .list_folder_threads(FolderScope::Role(SystemRole::Drafts), None, 20, None)
            .expect("unified drafts")
            .items
            .is_empty(),
        "trashed Gmail drafts with [DRAFT, TRASH] must never resurrect in Unified Drafts"
    );
    assert!(
        store
            .list_folder_threads(
                FolderScope::Collection(drafts_col),
                Some(account.id),
                20,
                None
            )
            .expect("account drafts")
            .items
            .is_empty(),
        "trashed Gmail drafts must stay out of per-account Drafts"
    );
    assert!(
        store
            .search_threads(&parse_search_query("in:drafts"), 20)
            .expect("in:drafts")
            .is_empty()
    );
    let counts = store
        .count_mailbox_folders()
        .expect("counts after gmail sync");
    assert_eq!(counts.drafts, 0);
    assert_eq!(counts.trash, 2);
    assert_eq!(
        store
            .list_folder_threads(FolderScope::Trash, None, 20, None)
            .expect("trash list")
            .items
            .len(),
        2
    );

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn gmail_untrash_restores_standalone_and_mixed_drafts_without_touching_draft_label() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.untrash".to_string()));
    let recorded = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));
    let history_pass = Arc::new(AtomicUsize::new(0));

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "alice@example.test",
            "historyId": "300"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "SENT", "name": "SENT", "type": "system" },
                { "id": "DRAFT", "name": "DRAFT", "type": "system" },
                { "id": "TRASH", "name": "TRASH", "type": "system" },
                { "id": "SPAM", "name": "SPAM", "type": "system" }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [
                { "id": "gm-standalone-draft", "threadId": "gt-standalone" },
                { "id": "gm-mixed-inbox", "threadId": "gt-mixed" },
                { "id": "gm-mixed-draft", "threadId": "gt-mixed" }
            ]
        })))
        .mount(&server)
        .await;

    let standalone_raw = sample_rfc5322(
        "alice@example.test",
        "bob@example.test",
        "Standalone Gmail Draft",
        "<standalone-gmail-draft@example.test>",
        "Draft body",
    );
    let mixed_inbox_raw = sample_rfc5322(
        "bob@example.test",
        "alice@example.test",
        "Mixed Gmail Thread",
        "<mixed-gmail-inbox@example.test>",
        "Incoming message",
    );
    let mixed_draft_raw = sample_rfc5322(
        "alice@example.test",
        "bob@example.test",
        "Re: Mixed Gmail Thread",
        "<mixed-gmail-draft@example.test>",
        "Reply draft",
    );

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/gm-standalone-draft"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gm-standalone-draft",
            "threadId": "gt-standalone",
            "labelIds": ["DRAFT"],
            "raw": standalone_raw
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/gm-mixed-inbox"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gm-mixed-inbox",
            "threadId": "gt-mixed",
            "labelIds": ["INBOX"],
            "raw": mixed_inbox_raw
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/gm-mixed-draft"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gm-mixed-draft",
            "threadId": "gt-mixed",
            "labelIds": ["DRAFT"],
            "raw": mixed_draft_raw
        })))
        .mount(&server)
        .await;

    for mid in ["gm-standalone-draft", "gm-mixed-inbox", "gm-mixed-draft"] {
        Mock::given(method("POST"))
            .and(path(format!("/gmail/v1/users/me/messages/{mid}/trash")))
            .respond_with(RecordingResponder {
                calls: Arc::clone(&recorded),
                status: 200,
                body: json!({ "id": mid }),
            })
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/gmail/v1/users/me/messages/{mid}/untrash")))
            .respond_with(RecordingResponder {
                calls: Arc::clone(&recorded),
                status: 200,
                body: json!({ "id": mid }),
            })
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/batchModify"))
        .respond_with(RecordingResponder {
            calls: Arc::clone(&recorded),
            status: 204,
            body: Value::Null,
        })
        .mount(&server)
        .await;

    struct UntrashHistoryResponder {
        pass: Arc<AtomicUsize>,
    }
    impl Respond for UntrashHistoryResponder {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let n = self.pass.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(200).set_body_json(json!({
                    "historyId": "301",
                    "history": [
                        {
                            "labelsRemoved": [
                                {
                                    "message": {
                                        "id": "gm-standalone-draft",
                                        "threadId": "gt-standalone",
                                        "labelIds": ["DRAFT"]
                                    },
                                    "labelIds": ["TRASH"]
                                }
                            ]
                        }
                    ]
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "historyId": "302",
                    "history": [
                        {
                            "labelsRemoved": [
                                {
                                    "message": {
                                        "id": "gm-mixed-inbox",
                                        "threadId": "gt-mixed",
                                        "labelIds": ["INBOX"]
                                    },
                                    "labelIds": ["TRASH"]
                                },
                                {
                                    "message": {
                                        "id": "gm-mixed-draft",
                                        "threadId": "gt-mixed",
                                        "labelIds": ["DRAFT"]
                                    },
                                    "labelIds": ["TRASH"]
                                }
                            ]
                        }
                    ]
                }))
            }
        }
    }

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(UntrashHistoryResponder {
            pass: Arc::clone(&history_pass),
        })
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let standalone_tid = store
        .list_folder_threads(FolderScope::Role(SystemRole::Drafts), None, 20, None)
        .expect("drafts")
        .items
        .into_iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("gt-standalone"))
        .expect("standalone draft thread")
        .id;
    let mixed_tid = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("inbox")
        .items
        .into_iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("gt-mixed"))
        .expect("mixed thread")
        .id;

    // 1. Standalone draft: trash -> flush -> untrash(false) -> flush -> sync.
    store
        .move_to_trash(account.id, standalone_tid)
        .expect("trash standalone");
    handle.flush_outbox().await.expect("flush standalone trash");
    wait_for_empty_mail_outbox(&store, account.id).await;

    store
        .untrash_thread(account.id, standalone_tid, false)
        .expect("untrash standalone");
    handle
        .flush_outbox()
        .await
        .expect("flush standalone untrash");
    wait_for_empty_mail_outbox(&store, account.id).await;
    handle
        .sync_now()
        .await
        .expect("sync after standalone untrash");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let standalone_summary = store
        .get_thread_summary(standalone_tid)
        .expect("summary")
        .expect("exists");
    assert!(!standalone_summary.in_inbox);
    assert!(!standalone_summary.in_trash_only);
    assert!(!standalone_summary.is_done_archived);
    let counts = store.count_mailbox_folders().expect("counts");
    assert_eq!(counts.drafts, 2);
    assert_eq!(counts.trash, 0);
    assert_eq!(counts.active_inbox, 1);

    // 2. Mixed Inbox + reply draft: trash -> flush -> untrash(true) -> flush -> sync.
    store
        .move_to_trash(account.id, mixed_tid)
        .expect("trash mixed");
    handle.flush_outbox().await.expect("flush mixed trash");
    wait_for_empty_mail_outbox(&store, account.id).await;

    store
        .untrash_thread(account.id, mixed_tid, true)
        .expect("untrash mixed");
    handle.flush_outbox().await.expect("flush mixed untrash");
    wait_for_empty_mail_outbox(&store, account.id).await;
    handle.sync_now().await.expect("sync after mixed untrash");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let mixed_summary = store
        .get_thread_summary(mixed_tid)
        .expect("summary")
        .expect("exists");
    assert!(mixed_summary.in_inbox);
    assert!(!mixed_summary.in_trash_only);
    let final_counts = store.count_mailbox_folders().expect("final counts");
    assert_eq!(final_counts.active_inbox, 1);
    assert_eq!(final_counts.drafts, 2);
    assert_eq!(final_counts.trash, 0);

    let calls = recorded.lock().await;
    assert!(
        calls.iter().any(|(m, p, _)| m == "POST"
            && p == "/gmail/v1/users/me/messages/gm-standalone-draft/untrash"),
        "standalone draft untrash must call messages.untrash: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|(m, p, _)| m == "POST"
                && p == "/gmail/v1/users/me/messages/gm-mixed-inbox/untrash"),
        "mixed inbox untrash must call messages.untrash: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|(m, p, _)| m == "POST"
                && p == "/gmail/v1/users/me/messages/gm-mixed-draft/untrash"),
        "mixed draft untrash must call messages.untrash: {calls:?}"
    );
    assert!(
        calls.iter().any(|(m, p, b)| {
            m == "POST"
                && p == "/gmail/v1/users/me/messages/batchModify"
                && b["ids"] == json!(["gm-mixed-inbox"])
                && b["addLabelIds"] == json!(["INBOX"])
        }),
        "mixed untrash(true) must restore INBOX only on non-draft message: {calls:?}"
    );
    for (_, path, body) in calls.iter() {
        if path.ends_with("/modify") || path.ends_with("/batchModify") {
            let ids = body["ids"].as_array().cloned().unwrap_or_default();
            assert!(
                !ids.iter()
                    .any(|v| v.as_str() == Some("gm-standalone-draft"))
                    && !ids.iter().any(|v| v.as_str() == Some("gm-mixed-draft")),
                "Gmail batchModify must never modify draft labels during untrash: {body}"
            );
            let add = body["addLabelIds"].as_array().cloned().unwrap_or_default();
            let rem = body["removeLabelIds"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            assert!(
                !add.iter().any(|v| v.as_str() == Some("DRAFT"))
                    && !rem.iter().any(|v| v.as_str() == Some("DRAFT")),
                "Gmail modify must never touch DRAFT label: {body}"
            );
        }
    }

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn gmail_retrying_upsert_draft_blocks_trash_threads_until_upload_succeeds() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.retry-order".to_string()));
    let recorded = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let draft_attempts = Arc::new(AtomicUsize::new(0));

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "alice@example.test",
            "historyId": "400"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "DRAFT", "name": "DRAFT", "type": "system" },
                { "id": "TRASH", "name": "TRASH", "type": "system" }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "messages": [] })))
        .mount(&server)
        .await;

    struct FlakyDraftResponder {
        attempts: Arc<AtomicUsize>,
        recorded: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }
    impl Respond for FlakyDraftResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            self.recorded
                .lock()
                .expect("recorded lock")
                .push((req.method.to_string(), req.url.path().to_string()));
            if attempt == 0 {
                ResponseTemplate::new(403).set_body_json(json!({
                    "error": { "code": 403, "message": "temporary refusal" }
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "id": "draft-remote-retry",
                    "message": { "id": "gm-retry-draft", "threadId": "gt-retry-draft" }
                }))
            }
        }
    }

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/drafts"))
        .respond_with(FlakyDraftResponder {
            attempts: Arc::clone(&draft_attempts),
            recorded: Arc::clone(&recorded),
        })
        .mount(&server)
        .await;

    struct TrashCallResponder {
        recorded: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }
    impl Respond for TrashCallResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            self.recorded
                .lock()
                .expect("recorded lock")
                .push((req.method.to_string(), req.url.path().to_string()));
            ResponseTemplate::new(200).set_body_json(json!({ "id": "gt-retry-draft" }))
        }
    }

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/gm-retry-draft/trash"))
        .respond_with(TrashCallResponder {
            recorded: Arc::clone(&recorded),
        })
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let mut cfg = fast_coordinator_config();
    cfg.base_backoff = Duration::from_millis(200);
    cfg.max_backoff = Duration::from_millis(400);
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        cfg,
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let raw_draft = store
        .blobs()
        .write_raw_eml(
            account.id,
            b"From: alice@example.test\r\nTo: bob@example.test\r\nSubject: Retry Draft\r\n\r\nWait before trash",
        )
        .expect("blob");
    let saved = store
        .save_draft(DraftSaveRequest {
            account_id: account.id,
            draft_message_id: None,
            thread_id: None,
            remote_draft_id: None,
            from: EmailAddress::new(Some("Alice"), "alice@example.test"),
            to: vec![EmailAddress::new(None::<String>, "bob@example.test")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Retry Draft".to_string(),
            snippet: "Wait before trash".to_string(),
            raw_eml_relpath: raw_draft.relpath,
            now: Utc::now(),
        })
        .expect("save draft");

    // First flush hits 403 Refused -> UpsertDraft enters RetryBackoff with future next_retry_at.
    handle.flush_outbox().await.expect("first flush");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let pending = store
            .list_pending_mail_outbox(account.id)
            .expect("pending outbox");
        if pending
            .iter()
            .any(|m| m.status == pigeon_core::model::OutboxStatus::RetryBackoff)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected UpsertDraft to enter RetryBackoff, got {pending:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Trash while UpsertDraft is in RetryBackoff and flush immediately; TrashThreads must wait.
    store
        .move_to_trash(account.id, saved.thread_id)
        .expect("trash retrying draft");
    handle.flush_outbox().await.expect("flush while retrying");
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        store
            .list_pending_mail_outbox(account.id)
            .expect("still blocked")
            .len(),
        2,
        "TrashThreads must stay queued behind retrying UpsertDraft"
    );

    // Both mutations must eventually complete in strict order: retry UpsertDraft -> TrashThreads.
    wait_for_empty_mail_outbox(&store, account.id).await;

    let calls = recorded.lock().expect("recorded lock").clone();
    assert_eq!(
        calls.as_slice(),
        &[
            ("POST".to_string(), "/gmail/v1/users/me/drafts".to_string()),
            ("POST".to_string(), "/gmail/v1/users/me/drafts".to_string()),
            (
                "POST".to_string(),
                "/gmail/v1/users/me/messages/gm-retry-draft/trash".to_string()
            ),
        ]
    );
    let counts = store.count_mailbox_folders().expect("counts");
    assert_eq!(counts.drafts, 0);
    assert_eq!(counts.trash, 1);

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn gmail_delete_forever_in_split_threads_deletes_only_trash_or_spam_messages() {
    use wiremock::matchers::path_regex;

    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.split-del".to_string()));
    let deleted_paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "alice@example.test",
            "historyId": "500"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "TRASH", "name": "TRASH", "type": "system" },
                { "id": "SPAM", "name": "SPAM", "type": "system" }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .and(query_param("labelIds", "TRASH"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [
                { "id": "gm-empty-trash", "threadId": "gt-split-empty" }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [
                { "id": "gm-trashed", "threadId": "gt-split-trash" },
                { "id": "gm-trash-inbox", "threadId": "gt-split-trash" },
                { "id": "gm-spam", "threadId": "gt-split-spam" },
                { "id": "gm-spam-inbox", "threadId": "gt-split-spam" },
                { "id": "gm-empty-trash", "threadId": "gt-split-empty" },
                { "id": "gm-empty-inbox", "threadId": "gt-split-empty" }
            ]
        })))
        .mount(&server)
        .await;

    for (id, tid, labels, subject) in [
        (
            "gm-trashed",
            "gt-split-trash",
            json!(["TRASH"]),
            "Split Trash",
        ),
        (
            "gm-trash-inbox",
            "gt-split-trash",
            json!(["INBOX"]),
            "Re: Split Trash",
        ),
        ("gm-spam", "gt-split-spam", json!(["SPAM"]), "Split Spam"),
        (
            "gm-spam-inbox",
            "gt-split-spam",
            json!(["INBOX"]),
            "Re: Split Spam",
        ),
        (
            "gm-empty-trash",
            "gt-split-empty",
            json!(["TRASH"]),
            "Empty Split Trash",
        ),
        (
            "gm-empty-inbox",
            "gt-split-empty",
            json!(["INBOX"]),
            "Re: Empty Split Trash",
        ),
    ] {
        let raw = sample_rfc5322(
            "bob@example.test",
            "alice@example.test",
            subject,
            &format!("<{id}@example.test>"),
            subject,
        );
        Mock::given(method("GET"))
            .and(path(format!("/gmail/v1/users/me/messages/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id,
                "threadId": tid,
                "labelIds": labels,
                "raw": raw
            })))
            .mount(&server)
            .await;
    }

    struct DeletePathRecorder {
        paths: Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl Respond for DeletePathRecorder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            self.paths
                .lock()
                .expect("lock")
                .push(req.url.path().to_string());
            ResponseTemplate::new(204)
        }
    }

    Mock::given(method("DELETE"))
        .and(path_regex(r"^/gmail/v1/users/me/(messages|threads)/.+$"))
        .respond_with(DeletePathRecorder {
            paths: Arc::clone(&deleted_paths),
        })
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let trash_col = store
        .list_collections(account.id)
        .expect("collections")
        .into_iter()
        .find(|c| c.system_role == Some(SystemRole::Trash))
        .expect("trash collection")
        .id;
    let trash_split_tid = store
        .list_folder_threads(
            FolderScope::Collection(trash_col),
            Some(account.id),
            20,
            None,
        )
        .expect("per-account trash")
        .items
        .into_iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("gt-split-trash"))
        .expect("trash split thread")
        .id;
    let spam_split_tid = store
        .list_folder_threads(
            FolderScope::Role(SystemRole::Spam),
            Some(account.id),
            20,
            None,
        )
        .expect("spam")
        .items
        .into_iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("gt-split-spam"))
        .expect("spam split thread")
        .id;

    store
        .delete_thread_forever(account.id, trash_split_tid)
        .expect("delete trash split forever");
    store
        .delete_thread_forever(account.id, spam_split_tid)
        .expect("delete spam split forever");
    handle.flush_outbox().await.expect("flush deletes");
    wait_for_empty_mail_outbox(&store, account.id).await;

    let mut calls = deleted_paths.lock().expect("lock").clone();
    calls.sort();
    assert_eq!(
        calls,
        vec![
            "/gmail/v1/users/me/messages/gm-spam".to_string(),
            "/gmail/v1/users/me/messages/gm-trashed".to_string(),
        ],
        "Gmail DeleteForever must delete ONLY Trash/Spam messages and never Inbox or whole thread"
    );
    assert!(
        store
            .find_message_id_by_remote(account.id, "gm-trash-inbox")
            .expect("lookup")
            .is_some()
    );
    assert!(
        store
            .find_message_id_by_remote(account.id, "gm-spam-inbox")
            .expect("lookup")
            .is_some()
    );
    assert!(
        store
            .find_message_id_by_remote(account.id, "gm-trashed")
            .expect("lookup")
            .is_none()
    );
    assert!(
        store
            .find_message_id_by_remote(account.id, "gm-spam")
            .expect("lookup")
            .is_none()
    );

    deleted_paths.lock().expect("lock").clear();
    store
        .empty_collection(account.id, trash_col)
        .expect("empty gmail trash");
    handle.flush_outbox().await.expect("flush empty trash");
    wait_for_empty_mail_outbox(&store, account.id).await;
    assert_eq!(
        *deleted_paths.lock().expect("lock"),
        vec!["/gmail/v1/users/me/messages/gm-empty-trash".to_string()]
    );
    assert!(
        store
            .find_message_id_by_remote(account.id, "gm-empty-inbox")
            .expect("lookup")
            .is_some()
    );
    assert!(
        store
            .find_message_id_by_remote(account.id, "gm-empty-trash")
            .expect("lookup")
            .is_none()
    );

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn gmail_split_delete_forever_with_mark_read_preserves_live_inbox_message() {
    use wiremock::matchers::path_regex;

    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.split-rd".to_string()));
    let deleted_paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "TRASH", "name": "TRASH", "type": "system" },
                { "id": "UNREAD", "name": "UNREAD", "type": "system" }
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "alice@example.test",
            "historyId": "9200"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [
                { "id": "gm-rd-trash", "threadId": "gt-rd-split" },
                { "id": "gm-rd-live", "threadId": "gt-rd-split" }
            ]
        })))
        .mount(&server)
        .await;

    for (id, labels, subject) in [
        ("gm-rd-trash", json!(["TRASH"]), "Split Read Delete"),
        (
            "gm-rd-live",
            json!(["INBOX", "UNREAD"]),
            "Re: Split Read Delete",
        ),
    ] {
        let raw = sample_rfc5322(
            "bob@example.test",
            "alice@example.test",
            subject,
            &format!("<{id}@example.test>"),
            subject,
        );
        Mock::given(method("GET"))
            .and(path(format!("/gmail/v1/users/me/messages/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id,
                "threadId": "gt-rd-split",
                "labelIds": labels,
                "raw": raw
            })))
            .mount(&server)
            .await;
    }

    Mock::given(method("POST"))
        .and(path_regex(r"^/gmail/v1/users/me/messages/.+/modify$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gm-rd-live",
            "labelIds": ["INBOX"]
        })))
        .mount(&server)
        .await;

    struct DeletePathRecorder {
        paths: Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl Respond for DeletePathRecorder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            self.paths
                .lock()
                .expect("lock")
                .push(req.url.path().to_string());
            ResponseTemplate::new(204)
        }
    }
    Mock::given(method("DELETE"))
        .and(path_regex(r"^/gmail/v1/users/me/(messages|threads)/.+$"))
        .respond_with(DeletePathRecorder {
            paths: Arc::clone(&deleted_paths),
        })
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let split_tid = store
        .list_folder_threads(
            FolderScope::Role(SystemRole::Inbox),
            Some(account.id),
            20,
            None,
        )
        .expect("inbox list")
        .items
        .into_iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("gt-rd-split"))
        .expect("split thread")
        .id;

    store
        .set_unread(account.id, split_tid, false)
        .expect("queue mark read");
    store
        .delete_thread_forever(account.id, split_tid)
        .expect("queue delete forever");
    handle.flush_outbox().await.expect("flush outbox");
    wait_for_empty_mail_outbox(&store, account.id).await;

    assert_eq!(
        *deleted_paths.lock().expect("lock"),
        vec!["/gmail/v1/users/me/messages/gm-rd-trash".to_string()]
    );
    assert!(
        store
            .find_message_id_by_remote(account.id, "gm-rd-trash")
            .expect("lookup deleted")
            .is_none()
    );
    assert!(
        store
            .find_message_id_by_remote(account.id, "gm-rd-live")
            .expect("lookup live")
            .is_some()
    );
    assert!(
        store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Inbox),
                Some(account.id),
                20,
                None
            )
            .expect("inbox after flush")
            .items
            .iter()
            .any(|t| t.id == split_tid),
        "live Gmail Inbox message must stay visible in Inbox after MarkRead + DeleteForever"
    );
    assert_eq!(
        store
            .purge_expired_soft_orphans(Utc::now() + chrono::Duration::days(8))
            .expect("purge"),
        0
    );

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn gmail_subject_rename_reply_after_imap_migration_stays_in_same_nine_message_thread() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> =
        Arc::new(StaticToken("ya29.subject-rename".to_string()));

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "SENT", "name": "SENT", "type": "system" }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .and(query_param("startHistoryId", "500"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "historyId": "501",
            "history": [{
                "id": "501",
                "messagesAdded": [{
                    "message": { "id": "gm-sr-9", "threadId": "gt-sr-new" }
                }]
            }]
        })))
        .mount(&server)
        .await;

    let refs_value = (1..=8)
        .map(|i| format!("<sr-{i}@counsel.test>"))
        .collect::<Vec<_>>()
        .join(" ");
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/gm-sr-9"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gm-sr-9",
            "threadId": "gt-sr-new",
            "labelIds": ["INBOX", "UNREAD"],
            "snippet": "Final revised agreement attached",
            "internalDate": "1798200009000",
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    { "name": "From", "value": "Partner <partner@counsel.test>" },
                    { "name": "To", "value": "alice@example.test" },
                    { "name": "Subject", "value": "Re: Updated Agreement Title" },
                    { "name": "Message-ID", "value": "<sr-9@counsel.test>" },
                    { "name": "In-Reply-To", "value": "<sr-8@counsel.test>" },
                    { "name": "References", "value": refs_value },
                    { "name": "Date", "value": "Fri, 25 Dec 2026 12:00:09 +0000" }
                ],
                "body": {
                    "size": 32,
                    "data": URL_SAFE_NO_PAD.encode("Final revised agreement attached")
                }
            }
        })))
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let mut account = seed_google_api_account(&store, "alice@example.test");
    account.mail_sync_cursor = SyncCursor::Gmail {
        history_id: Some("500".to_string()),
        backfill_page_token: None,
    };
    store.upsert_account(&account).expect("update cursor");

    let inbox_id = pigeon_core::model::CollectionId::new_v7();
    let all_mail_id = pigeon_core::model::CollectionId::new_v7();
    for (id, remote_id, name, role) in [
        (inbox_id, "INBOX", "Inbox", Some(SystemRole::Inbox)),
        (
            all_mail_id,
            GMAIL_ALL_MAIL_REMOTE_ID,
            "All Mail",
            Some(SystemRole::AllMail),
        ),
    ] {
        store
            .upsert_collection(&pigeon_core::model::Collection {
                id,
                account_id: account.id,
                remote_id: remote_id.to_string(),
                display_name: name.to_string(),
                kind: CollectionKind::GmailLabel,
                system_role: role,
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: Default::default(),
            })
            .expect("collection");
    }

    let mut seeded = Vec::new();
    for i in 1..=8i64 {
        let sent_at = Utc
            .timestamp_millis_opt(1_798_200_000_000 + i * 1_000)
            .unwrap();
        let prev = (i > 1).then(|| format!("<sr-{}@counsel.test>", i - 1));
        let refs = (1..i)
            .map(|k| format!("<sr-{k}@counsel.test>"))
            .collect::<Vec<_>>();
        seeded.push(pigeon_store::IngestMessage {
            message: pigeon_core::model::Message {
                id: pigeon_core::model::MessageId::new_v7(),
                thread_id: pigeon_core::model::ThreadId::new_v7(),
                account_id: account.id,
                remote_id: format!("gm-sr-{i}"),
                rfc_message_id: Some(format!("<sr-{i}@counsel.test>")),
                header_fingerprint: format!("fp-sr-{i}"),
                orphaned_at: None,
                in_reply_to: prev,
                references: refs,
                from: vec![EmailAddress::new(Some("Partner"), "partner@counsel.test")],
                to: vec![EmailAddress::new(None::<String>, "alice@example.test")],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: Vec::new(),
                subject: if i == 1 {
                    "Original Agreement Title".to_string()
                } else {
                    "Re: Updated Agreement Title".to_string()
                },
                novel_snippet: format!("Msg {i}"),
                plain_search_text: format!("Body {i}"),
                sent_at,
                received_at: sent_at,
                is_unread: false,
                is_starred: false,
                is_draft: false,
                is_optimistic_send: false,
                body_cache_state: pigeon_core::model::BodyCacheState::BodyCached,
                sanitized_html_relpath: Some(format!("rendered/sr-{i}.ast.json")),
                quoted_html_relpath: None,
                raw_eml_relpath: Some(format!("eml/sr-{i}.eml.zst")),
            },
            remote_thread_id: Some(if i == 1 { "gt-sr-old" } else { "gt-sr-new" }.to_string()),
            collection_ids: vec![(inbox_id, None), (all_mail_id, None)],
            attachments: Vec::new(),
            invite_links: Vec::new(),
        });
    }
    store
        .apply_mail_sync_batch(
            account.id,
            pigeon_store::MailSyncBatch {
                upserted_messages: seeded,
                ..Default::default()
            },
        )
        .expect("seed 8-msg thread");

    let before = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("inbox before");
    assert_eq!(before.items.len(), 1);
    let existing_tid = before.items[0].id;
    assert_eq!(before.items[0].message_count, 8);

    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("history sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let after = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("inbox after");
    assert_eq!(
        after.items.len(),
        1,
        "reply #9 after subject rename must stay in the existing thread, never creating a 1-message orphan"
    );
    assert_eq!(after.items[0].id, existing_tid);
    assert_eq!(after.items[0].message_count, 9);

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn gmail_whole_thread_get_expands_older_siblings_on_initial_and_history_sync() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> =
        Arc::new(StaticToken("ya29.whole-thread".to_string()));
    let thread_get_calls = Arc::new(AtomicUsize::new(0));
    let thread_get_calls_bg = Arc::clone(&thread_get_calls);

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "alice@example.test",
            "historyId": "900"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "SENT", "name": "SENT", "type": "system" }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [{ "id": "gm-15", "threadId": "gt-long" }]
        })))
        .mount(&server)
        .await;

    let make_msg_json = |id: &str,
                         tid: &str,
                         num: usize,
                         labels: Vec<&str>,
                         include_body: bool|
     -> Value {
        let mut headers = vec![
            json!({ "name": "From", "value": "bob@example.test" }),
            json!({ "name": "To", "value": "alice@example.test" }),
            json!({ "name": "Subject", "value": "Long Active Conversation" }),
            json!({ "name": "Message-ID", "value": format!("<{id}@example.test>") }),
            json!({ "name": "Date", "value": format!("Fri, 25 Dec 2026 09:{:02}:00 +0000", num) }),
        ];
        if num > 1 {
            headers.push(
                json!({ "name": "In-Reply-To", "value": format!("<gm-{}@example.test>", num - 1) }),
            );
            headers.push(json!({ "name": "References", "value": format!("<gm-1@example.test> <gm-{}@example.test>", num - 1) }));
        }
        let mut payload = json!({
            "mimeType": "text/plain",
            "headers": headers
        });
        if include_body {
            payload["body"] = json!({
                "size": 24,
                "data": URL_SAFE_NO_PAD.encode(format!("Full body of message {num}"))
            });
        }
        json!({
            "id": id,
            "threadId": tid,
            "labelIds": labels,
            "snippet": format!("Snippet {num}"),
            "internalDate": (1_798_189_200_000i64 + (num as i64) * 60_000).to_string(),
            "payload": payload
        })
    };

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/gm-15"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(make_msg_json(
            "gm-15",
            "gt-long",
            15,
            vec!["INBOX", "UNREAD"],
            true,
        )))
        .mount(&server)
        .await;

    let initial_thread_msgs: Vec<Value> = (1..=15)
        .map(|i| {
            let labels = if i == 15 {
                vec!["INBOX", "UNREAD"]
            } else {
                vec!["INBOX"]
            };
            make_msg_json(&format!("gm-{i}"), "gt-long", i, labels, false)
        })
        .collect();
    let thread_get_pass = Arc::new(AtomicUsize::new(0));
    let thread_get_pass_bg = Arc::clone(&thread_get_pass);
    let make_msg_16_meta = make_msg_json("gm-16", "gt-long", 16, vec!["INBOX", "UNREAD"], false);
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/gt-long"))
        .and(query_param("format", "metadata"))
        .respond_with(move |_req: &Request| {
            thread_get_calls_bg.fetch_add(1, Ordering::SeqCst);
            let pass = thread_get_pass_bg.fetch_add(1, Ordering::SeqCst);
            let mut msgs = initial_thread_msgs.clone();
            if pass > 0 {
                msgs.push(make_msg_16_meta.clone());
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "gt-long",
                "messages": msgs
            }))
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .and(query_param("startHistoryId", "900"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "historyId": "901",
            "history": [{
                "id": "901",
                "messagesAdded": [
                    { "message": { "id": "gm-16", "threadId": "gt-long" } },
                    { "message": { "id": "gm-r2", "threadId": "gt-revived" } }
                ]
            }]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/gm-16"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(make_msg_json(
            "gm-16",
            "gt-long",
            16,
            vec!["INBOX", "UNREAD"],
            true,
        )))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/gm-r2"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gm-r2",
            "threadId": "gt-revived",
            "labelIds": ["INBOX", "UNREAD"],
            "snippet": "Revived reply",
            "internalDate": "1798199000000",
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    { "name": "From", "value": "carol@example.test" },
                    { "name": "To", "value": "alice@example.test" },
                    { "name": "Subject", "value": "Re: Revived Thread" },
                    { "name": "Message-ID", "value": "<r2@example.test>" },
                    { "name": "In-Reply-To", "value": "<r1@example.test>" },
                    { "name": "References", "value": "<r1@example.test>" },
                    { "name": "Date", "value": "Fri, 25 Dec 2026 11:00:00 +0000" }
                ],
                "body": { "size": 13, "data": URL_SAFE_NO_PAD.encode("Revived reply") }
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/gt-revived"))
        .and(query_param("format", "metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gt-revived",
            "messages": [
                {
                    "id": "gm-r1",
                    "threadId": "gt-revived",
                    "labelIds": ["INBOX"],
                    "snippet": "Old root",
                    "internalDate": "1798100000000",
                    "payload": {
                        "headers": [
                            { "name": "From", "value": "carol@example.test" },
                            { "name": "To", "value": "alice@example.test" },
                            { "name": "Subject", "value": "Revived Thread" },
                            { "name": "Message-ID", "value": "<r1@example.test>" },
                            { "name": "Date", "value": "Thu, 24 Dec 2026 08:00:00 +0000" }
                        ]
                    }
                },
                {
                    "id": "gm-r2",
                    "threadId": "gt-revived",
                    "labelIds": ["INBOX", "UNREAD"],
                    "snippet": "Revived reply",
                    "internalDate": "1798199000000",
                    "payload": {
                        "headers": [
                            { "name": "From", "value": "carol@example.test" },
                            { "name": "To", "value": "alice@example.test" },
                            { "name": "Subject", "value": "Re: Revived Thread" },
                            { "name": "Message-ID", "value": "<r2@example.test>" },
                            { "name": "In-Reply-To", "value": "<r1@example.test>" },
                            { "name": "References", "value": "<r1@example.test>" },
                            { "name": "Date", "value": "Fri, 25 Dec 2026 11:00:00 +0000" }
                        ]
                    }
                }
            ]
        })))
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let inbox_initial = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("inbox initial");
    assert_eq!(inbox_initial.items.len(), 1);
    assert_eq!(inbox_initial.items[0].message_count, 15);
    assert!(thread_get_calls.load(Ordering::SeqCst) >= 1);

    let detail_initial = store
        .get_thread_detail(inbox_initial.items[0].id)
        .expect("detail")
        .expect("exists");
    assert_eq!(detail_initial.messages.len(), 15);
    let msg15 = detail_initial
        .messages
        .iter()
        .find(|m| m.remote_id == "gm-15")
        .expect("gm-15");
    assert_eq!(
        msg15.body_cache_state,
        pigeon_core::model::BodyCacheState::BodyCached
    );
    assert!(
        detail_initial
            .messages
            .iter()
            .filter(|m| m.remote_id != "gm-15")
            .all(|m| m.body_cache_state == pigeon_core::model::BodyCacheState::HeadersOnly)
    );

    handle.sync_now().await.expect("history sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let inbox_after = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("inbox after");
    assert_eq!(inbox_after.items.len(), 2);
    let long_thread = inbox_after
        .items
        .iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("gt-long"))
        .expect("gt-long");
    let revived_thread = inbox_after
        .items
        .iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("gt-revived"))
        .expect("gt-revived");
    assert_eq!(long_thread.message_count, 16);
    assert_eq!(revived_thread.message_count, 2);

    let long_detail = store
        .get_thread_detail(long_thread.id)
        .expect("long detail")
        .expect("exists");
    for cached_id in ["gm-15", "gm-16"] {
        let m = long_detail
            .messages
            .iter()
            .find(|m| m.remote_id == cached_id)
            .expect("cached msg");
        assert_eq!(
            m.body_cache_state,
            pigeon_core::model::BodyCacheState::BodyCached
        );
    }

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn gmail_multi_subthread_and_coalesced_mutations_update_all_scoped_messages() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.multi-sub".to_string()));
    let recorded = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));

    struct MultiRecorder {
        calls: Arc<Mutex<Vec<(String, String, Value)>>>,
        status: u16,
    }
    impl Respond for MultiRecorder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let method = req.method.to_string();
            let path = req.url.path().to_string();
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            if let Ok(mut guard) = self.calls.try_lock() {
                guard.push((method, path, body));
            }
            ResponseTemplate::new(self.status)
        }
    }

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "alice@example.test",
            "historyId": "600"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "SENT", "name": "SENT", "type": "system" },
                { "id": "DRAFT", "name": "DRAFT", "type": "system" },
                { "id": "TRASH", "name": "TRASH", "type": "system" },
                { "id": "SPAM", "name": "SPAM", "type": "system" },
                { "id": "Label_Project", "name": "Project", "type": "user" }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [
                { "id": "gm-a1", "threadId": "gt-sub-1" },
                { "id": "gm-a2", "threadId": "gt-sub-2" },
                { "id": "gm-a-sent", "threadId": "gt-sub-2" },
                { "id": "gm-a-draft", "threadId": "gt-sub-2" },
                { "id": "gm-b1", "threadId": "gt-b" },
                { "id": "gm-c1", "threadId": "gt-c" }
            ]
        })))
        .mount(&server)
        .await;

    let msg_defs = [
        (
            "gm-a1",
            "gt-sub-1",
            vec!["INBOX"],
            "bob@example.test",
            "alice@example.test",
            "Project Alpha",
            "<a1@example.test>",
            None,
            None,
            "1798180001000",
        ),
        (
            "gm-a2",
            "gt-sub-2",
            vec!["INBOX"],
            "bob@example.test",
            "alice@example.test",
            "Project Alpha Renamed",
            "<a2@example.test>",
            Some("<a1@example.test>"),
            Some("<a1@example.test>"),
            "1798180002000",
        ),
        (
            "gm-a-sent",
            "gt-sub-2",
            vec!["SENT"],
            "alice@example.test",
            "bob@example.test",
            "Re: Project Alpha Renamed",
            "<a-sent@example.test>",
            Some("<a2@example.test>"),
            Some("<a1@example.test> <a2@example.test>"),
            "1798180003000",
        ),
        (
            "gm-a-draft",
            "gt-sub-2",
            vec!["DRAFT"],
            "alice@example.test",
            "bob@example.test",
            "Re: Project Alpha Renamed",
            "<a-draft@example.test>",
            Some("<a-sent@example.test>"),
            Some("<a1@example.test> <a2@example.test> <a-sent@example.test>"),
            "1798180004000",
        ),
        (
            "gm-b1",
            "gt-b",
            vec!["INBOX"],
            "carol@example.test",
            "alice@example.test",
            "Conv B",
            "<b1@example.test>",
            None,
            None,
            "1798180005000",
        ),
        (
            "gm-c1",
            "gt-c",
            vec!["INBOX"],
            "dave@example.test",
            "alice@example.test",
            "Conv C",
            "<c1@example.test>",
            None,
            None,
            "1798180006000",
        ),
    ];

    for (id, tid, labels, from, to, subj, mid, irt, refs, date_ms) in msg_defs {
        let mut headers = vec![
            json!({ "name": "From", "value": from }),
            json!({ "name": "To", "value": to }),
            json!({ "name": "Subject", "value": subj }),
            json!({ "name": "Message-ID", "value": mid }),
            json!({ "name": "Date", "value": "Fri, 25 Dec 2026 09:00:00 +0000" }),
        ];
        if let Some(in_reply_to) = irt {
            headers.push(json!({ "name": "In-Reply-To", "value": in_reply_to }));
        }
        if let Some(references) = refs {
            headers.push(json!({ "name": "References", "value": references }));
        }
        Mock::given(method("GET"))
            .and(path(format!("/gmail/v1/users/me/messages/{id}")))
            .and(query_param("format", "full"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id,
                "threadId": tid,
                "labelIds": labels,
                "snippet": subj,
                "internalDate": date_ms,
                "payload": {
                    "mimeType": "text/plain",
                    "headers": headers,
                    "body": { "size": 4, "data": URL_SAFE_NO_PAD.encode("body") }
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path(format!("/gmail/v1/users/me/messages/{id}/trash")))
            .respond_with(MultiRecorder {
                calls: Arc::clone(&recorded),
                status: 200,
            })
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/gmail/v1/users/me/messages/{id}/untrash")))
            .respond_with(MultiRecorder {
                calls: Arc::clone(&recorded),
                status: 200,
            })
            .mount(&server)
            .await;
    }

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/batchModify"))
        .respond_with(MultiRecorder {
            calls: Arc::clone(&recorded),
            status: 204,
        })
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let inbox = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("inbox");
    assert_eq!(
        inbox.items.len(),
        3,
        "gt-sub-1 and gt-sub-2 must unify into one 4-message thread alongside conv_b and conv_c"
    );
    let conv_a = inbox
        .items
        .iter()
        .find(|t| t.message_count == 4)
        .expect("unified 4-message conv_a")
        .id;
    let conv_b = inbox
        .items
        .iter()
        .find(|t| t.subject == "Conv B")
        .expect("conv_b")
        .id;
    let conv_c = inbox
        .items
        .iter()
        .find(|t| t.subject == "Conv C")
        .expect("conv_c")
        .id;

    let collections = store.list_collections(account.id).expect("collections");
    let inbox_col = collections
        .iter()
        .find(|c| c.remote_id == "INBOX")
        .expect("INBOX")
        .id;
    let project_col = collections
        .iter()
        .find(|c| c.remote_id == "Label_Project")
        .expect("Label_Project")
        .id;

    // 1. Coalesced bulk Archive across all 3 conversations (conv_a spans gt-sub-1 + gt-sub-2).
    store.mark_done_archive(account.id, conv_a).expect("done a");
    store.mark_done_archive(account.id, conv_b).expect("done b");
    store.mark_done_archive(account.id, conv_c).expect("done c");
    handle.flush_outbox().await.expect("flush bulk done");
    wait_for_empty_mail_outbox(&store, account.id).await;

    let mut archived_ids = std::collections::BTreeSet::new();
    for (m, p, b) in recorded.lock().await.drain(..) {
        if m == "POST"
            && p == "/gmail/v1/users/me/messages/batchModify"
            && b["removeLabelIds"] == json!(["INBOX"])
        {
            for id in b["ids"].as_array().expect("ids array") {
                archived_ids.insert(id.as_str().unwrap().to_string());
            }
        }
    }
    assert_eq!(
        archived_ids,
        ["gm-a1", "gm-a2", "gm-b1", "gm-c1"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        "bulk archive must mutate both gt-sub-1 and gt-sub-2 messages plus conv_b/conv_c, excluding draft/sent"
    );

    // 2. Reopen conv_a -> restores INBOX on BOTH gm-a1 and gm-a2.
    store.reopen_to_inbox(account.id, conv_a).expect("reopen a");
    handle.flush_outbox().await.expect("flush reopen");
    wait_for_empty_mail_outbox(&store, account.id).await;

    let reopen_calls: Vec<_> = recorded.lock().await.drain(..).collect();
    let reopen_ids: std::collections::BTreeSet<String> = reopen_calls
        .iter()
        .filter(|(m, p, b)| {
            m == "POST"
                && p == "/gmail/v1/users/me/messages/batchModify"
                && b["addLabelIds"] == json!(["INBOX"])
        })
        .flat_map(|(_, _, b)| b["ids"].as_array().cloned().unwrap_or_default())
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    assert_eq!(
        reopen_ids,
        ["gm-a1", "gm-a2"].into_iter().map(str::to_string).collect()
    );

    // 3. Move conv_a from INBOX to Label_Project -> updates BOTH gm-a1 and gm-a2.
    store
        .move_thread(account.id, conv_a, project_col, Some(inbox_col))
        .expect("move a");
    handle.flush_outbox().await.expect("flush move");
    wait_for_empty_mail_outbox(&store, account.id).await;

    let move_calls: Vec<_> = recorded.lock().await.drain(..).collect();
    assert!(
        move_calls.iter().any(|(m, p, b)| {
            let ids: std::collections::BTreeSet<_> = b["ids"]
                .as_array()
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            m == "POST"
                && p == "/gmail/v1/users/me/messages/batchModify"
                && b["addLabelIds"] == json!(["Label_Project"])
                && b["removeLabelIds"] == json!(["INBOX"])
                && ids == ["gm-a1", "gm-a2"].into_iter().collect()
        }),
        "move must update both sub-threads: {move_calls:?}"
    );

    // 4. Mark Spam + Unspam on conv_a (spans gt-sub-1, gt-sub-2, plus reply draft).
    store
        .set_thread_spam(account.id, conv_a, true)
        .expect("spam a");
    handle.flush_outbox().await.expect("flush spam");
    wait_for_empty_mail_outbox(&store, account.id).await;

    let spam_calls: Vec<_> = recorded.lock().await.drain(..).collect();
    let spammed_ids: std::collections::BTreeSet<String> = spam_calls
        .iter()
        .filter(|(m, p, b)| {
            m == "POST"
                && p == "/gmail/v1/users/me/messages/batchModify"
                && b["addLabelIds"] == json!(["SPAM"])
                && b["removeLabelIds"] == json!(["INBOX"])
        })
        .flat_map(|(_, _, b)| b["ids"].as_array().cloned().unwrap_or_default())
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    assert_eq!(
        spammed_ids,
        ["gm-a1", "gm-a2", "gm-a-draft"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );

    store
        .set_thread_spam(account.id, conv_a, false)
        .expect("unspam a");
    handle.flush_outbox().await.expect("flush unspam");
    wait_for_empty_mail_outbox(&store, account.id).await;

    let unspam_calls: Vec<_> = recorded.lock().await.drain(..).collect();
    assert!(
        unspam_calls.iter().any(|(m, p, b)| {
            let ids: std::collections::BTreeSet<_> = b["ids"]
                .as_array()
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            m == "POST"
                && p == "/gmail/v1/users/me/messages/batchModify"
                && b["addLabelIds"] == json!(["INBOX"])
                && b["removeLabelIds"] == json!(["SPAM"])
                && ids == ["gm-a1", "gm-a2"].into_iter().collect()
        }),
        "unspam must restore INBOX to gm-a1 and gm-a2: {unspam_calls:?}"
    );
    assert!(
        unspam_calls.iter().any(|(m, p, b)| {
            m == "POST"
                && p == "/gmail/v1/users/me/messages/batchModify"
                && b["addLabelIds"] == json!([])
                && b["removeLabelIds"] == json!(["SPAM"])
                && b["ids"] == json!(["gm-a-draft"])
        }),
        "unspam must remove SPAM from draft without adding INBOX: {unspam_calls:?}"
    );

    // 5. Trash + Untrash(true) on conv_a across both sub-threads + draft.
    store.move_to_trash(account.id, conv_a).expect("trash a");
    handle.flush_outbox().await.expect("flush trash");
    wait_for_empty_mail_outbox(&store, account.id).await;

    let trash_paths: std::collections::BTreeSet<String> =
        recorded.lock().await.drain(..).map(|(_, p, _)| p).collect();
    assert_eq!(
        trash_paths,
        [
            "/gmail/v1/users/me/messages/gm-a1/trash",
            "/gmail/v1/users/me/messages/gm-a2/trash",
            "/gmail/v1/users/me/messages/gm-a-draft/trash",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    );

    store
        .untrash_thread(account.id, conv_a, true)
        .expect("untrash a");
    handle.flush_outbox().await.expect("flush untrash");
    wait_for_empty_mail_outbox(&store, account.id).await;

    let untrash_calls: Vec<_> = recorded.lock().await.drain(..).collect();
    let untrash_paths: std::collections::BTreeSet<String> = untrash_calls
        .iter()
        .filter(|(_, p, _)| p.ends_with("/untrash"))
        .map(|(_, p, _)| p.clone())
        .collect();
    assert_eq!(
        untrash_paths,
        [
            "/gmail/v1/users/me/messages/gm-a1/untrash",
            "/gmail/v1/users/me/messages/gm-a2/untrash",
            "/gmail/v1/users/me/messages/gm-a-draft/untrash",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    );
    assert!(
        untrash_calls.iter().any(|(m, p, b)| {
            let ids: std::collections::BTreeSet<_> = b["ids"]
                .as_array()
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            m == "POST"
                && p == "/gmail/v1/users/me/messages/batchModify"
                && b["addLabelIds"] == json!(["INBOX"])
                && ids == ["gm-a1", "gm-a2"].into_iter().collect()
        }),
        "untrash(true) must restore INBOX only on non-draft/non-sent messages across both sub-threads: {untrash_calls:?}"
    );

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn gmail_partially_backfilled_archive_move_trash_covers_unstored_older_siblings_without_mutating_new_replies()
 {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.partial-mut".to_string()));
    let recorded = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));

    struct CallRecorder {
        calls: Arc<Mutex<Vec<(String, String, Value)>>>,
        status: u16,
    }
    impl Respond for CallRecorder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let method = req.method.to_string();
            let path = req.url.path().to_string();
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            if let Ok(mut guard) = self.calls.try_lock() {
                guard.push((method, path, body));
            }
            ResponseTemplate::new(self.status)
        }
    }

    let older_ms = (Utc::now().timestamp_millis() - 3_600_000).to_string();
    let recent_ms = (Utc::now().timestamp_millis() - 60_000).to_string();
    let future_ms = (Utc::now().timestamp_millis() + 300_000).to_string();

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/gt-partial-arch"))
        .and(query_param("format", "minimal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gt-partial-arch",
            "messages": [
                { "id": "gm-arch-old", "threadId": "gt-partial-arch", "labelIds": ["INBOX"], "internalDate": older_ms },
                { "id": "gm-arch-new", "threadId": "gt-partial-arch", "labelIds": ["INBOX"], "internalDate": recent_ms },
                { "id": "gm-arch-future", "threadId": "gt-partial-arch", "labelIds": ["INBOX"], "internalDate": future_ms },
                { "id": "gm-arch-draft", "threadId": "gt-partial-arch", "labelIds": ["DRAFT"], "internalDate": older_ms }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/gt-partial-move"))
        .and(query_param("format", "minimal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gt-partial-move",
            "messages": [
                { "id": "gm-move-old", "threadId": "gt-partial-move", "labelIds": ["INBOX"], "internalDate": older_ms },
                { "id": "gm-move-new", "threadId": "gt-partial-move", "labelIds": ["INBOX"], "internalDate": recent_ms }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/gt-partial-trash"))
        .and(query_param("format", "minimal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gt-partial-trash",
            "messages": [
                { "id": "gm-trash-old", "threadId": "gt-partial-trash", "labelIds": ["INBOX"], "internalDate": older_ms },
                { "id": "gm-trash-new", "threadId": "gt-partial-trash", "labelIds": ["INBOX"], "internalDate": recent_ms },
                { "id": "gm-trash-late-stored", "threadId": "gt-partial-trash", "labelIds": ["INBOX"], "internalDate": recent_ms }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/batchModify"))
        .respond_with(CallRecorder {
            calls: Arc::clone(&recorded),
            status: 204,
        })
        .mount(&server)
        .await;

    for mid in ["gm-trash-old", "gm-trash-new", "gm-trash-late-stored"] {
        Mock::given(method("POST"))
            .and(path(format!("/gmail/v1/users/me/messages/{mid}/trash")))
            .respond_with(CallRecorder {
                calls: Arc::clone(&recorded),
                status: 200,
            })
            .mount(&server)
            .await;
    }

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let inbox_col = pigeon_core::model::CollectionId::new_v7();
    let all_mail_col = pigeon_core::model::CollectionId::new_v7();
    let project_col = pigeon_core::model::CollectionId::new_v7();
    let trash_col = pigeon_core::model::CollectionId::new_v7();
    for (id, remote_id, name, role) in [
        (inbox_col, "INBOX", "Inbox", Some(SystemRole::Inbox)),
        (
            all_mail_col,
            "ALL_MAIL",
            "All Mail",
            Some(SystemRole::AllMail),
        ),
        (project_col, "Label_Project", "Project", None),
        (trash_col, "TRASH", "Trash", Some(SystemRole::Trash)),
    ] {
        store
            .upsert_collection(&pigeon_core::model::Collection {
                id,
                account_id: account.id,
                remote_id: remote_id.to_string(),
                display_name: name.to_string(),
                kind: pigeon_core::model::CollectionKind::GmailLabel,
                system_role: role,
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: Default::default(),
            })
            .expect("upsert col");
    }

    let seed_msg = |remote_id: &str, rtid: &str, subj: &str| {
        let now = Utc::now();
        pigeon_store::IngestMessage {
            message: pigeon_core::model::Message {
                id: pigeon_core::model::MessageId::new_v7(),
                thread_id: pigeon_core::model::ThreadId::new_v7(),
                account_id: account.id,
                remote_id: remote_id.to_string(),
                rfc_message_id: Some(format!("<{remote_id}@partial.test>")),
                header_fingerprint: format!("fp-{remote_id}"),
                orphaned_at: None,
                in_reply_to: None,
                references: Vec::new(),
                from: vec![pigeon_core::model::EmailAddress::new(
                    None::<String>,
                    "bob@example.test",
                )],
                to: vec![pigeon_core::model::EmailAddress::new(
                    None::<String>,
                    "alice@example.test",
                )],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: Vec::new(),
                subject: subj.to_string(),
                novel_snippet: subj.to_string(),
                plain_search_text: subj.to_string(),
                sent_at: now - chrono::Duration::minutes(1),
                received_at: now - chrono::Duration::minutes(1),
                is_unread: false,
                is_starred: false,
                is_draft: false,
                is_optimistic_send: false,
                body_cache_state: pigeon_core::model::BodyCacheState::BodyCached,
                sanitized_html_relpath: None,
                quoted_html_relpath: None,
                raw_eml_relpath: None,
            },
            remote_thread_id: Some(rtid.to_string()),
            collection_ids: vec![(inbox_col, None), (all_mail_col, None)],
            attachments: Vec::new(),
            invite_links: Vec::new(),
        }
    };

    let tids = store
        .apply_mail_sync_batch(
            account.id,
            pigeon_store::MailSyncBatch {
                upserted_messages: vec![
                    seed_msg("gm-arch-new", "gt-partial-arch", "Partial Archive"),
                    seed_msg("gm-move-new", "gt-partial-move", "Partial Move"),
                    seed_msg("gm-trash-new", "gt-partial-trash", "Partial Trash"),
                ],
                ..Default::default()
            },
        )
        .expect("seed partial threads");
    assert_eq!(tids.len(), 3);

    let inbox = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("list inbox");
    let arch_tid = inbox
        .items
        .iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("gt-partial-arch"))
        .expect("arch tid")
        .id;
    let move_tid = inbox
        .items
        .iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("gt-partial-move"))
        .expect("move tid")
        .id;
    let trash_tid = inbox
        .items
        .iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("gt-partial-trash"))
        .expect("trash tid")
        .id;

    // Queue Archive, Move, and Trash BEFORE a late stored reply arrives on gt-partial-trash.
    store
        .mark_done_archive(account.id, arch_tid)
        .expect("archive");
    store
        .move_thread(account.id, move_tid, project_col, Some(inbox_col))
        .expect("move");
    store.move_to_trash(account.id, trash_tid).expect("trash");

    // Simulate a late stored reply arriving on gt-partial-trash after Trash was queued.
    store
        .apply_mail_sync_batch(
            account.id,
            pigeon_store::MailSyncBatch {
                upserted_messages: vec![seed_msg(
                    "gm-trash-late-stored",
                    "gt-partial-trash",
                    "Re: Partial Trash",
                )],
                ..Default::default()
            },
        )
        .expect("late reply");

    let (dirty_tx, _dirty_rx) = async_channel::bounded(64);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.flush_outbox().await.expect("flush outbox");
    wait_for_empty_mail_outbox(&store, account.id).await;

    let calls: Vec<_> = recorded.lock().await.drain(..).collect();

    let archived_ids: std::collections::BTreeSet<String> = calls
        .iter()
        .filter(|(m, p, b)| {
            m == "POST"
                && p == "/gmail/v1/users/me/messages/batchModify"
                && b["addLabelIds"] == json!([])
                && b["removeLabelIds"] == json!(["INBOX"])
        })
        .flat_map(|(_, _, b)| b["ids"].as_array().cloned().unwrap_or_default())
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    assert_eq!(
        archived_ids,
        ["gm-arch-new", "gm-arch-old"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        "archive must cover unstored older INBOX sibling without touching future reply or draft: {calls:?}"
    );

    let moved_ids: std::collections::BTreeSet<String> = calls
        .iter()
        .filter(|(m, p, b)| {
            m == "POST"
                && p == "/gmail/v1/users/me/messages/batchModify"
                && b["addLabelIds"] == json!(["Label_Project"])
                && b["removeLabelIds"] == json!(["INBOX"])
        })
        .flat_map(|(_, _, b)| b["ids"].as_array().cloned().unwrap_or_default())
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    assert_eq!(
        moved_ids,
        ["gm-move-new", "gm-move-old"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        "move removing INBOX must cover unstored older INBOX sibling: {calls:?}"
    );

    let trashed_paths: std::collections::BTreeSet<String> = calls
        .iter()
        .filter(|(m, p, _)| m == "POST" && p.ends_with("/trash"))
        .map(|(_, p, _)| p.clone())
        .collect();
    assert_eq!(
        trashed_paths,
        [
            "/gmail/v1/users/me/messages/gm-trash-new/trash",
            "/gmail/v1/users/me/messages/gm-trash-old/trash",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        "trash must cover unstored older sibling while leaving locally-stored late reply untouched: {calls:?}"
    );

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn gmail_delete_forever_resolves_r_draft_id_and_never_deletes_messages_r_prefix() {
    use wiremock::matchers::path_regex;

    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.del-draft".to_string()));
    let delete_calls = Arc::new(Mutex::new(Vec::<String>::new()));

    struct DeleteRecorder {
        calls: Arc<Mutex<Vec<String>>>,
        forbidden_path: Option<String>,
    }
    impl Respond for DeleteRecorder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let p = req.url.path().to_string();
            if let Ok(mut guard) = self.calls.try_lock() {
                guard.push(p.clone());
            }
            if self.forbidden_path.as_deref() == Some(p.as_str()) {
                return ResponseTemplate::new(403).set_body_json(json!({
                    "error": { "code": 403, "message": "Insufficient Permission" }
                }));
            }
            ResponseTemplate::new(204)
        }
    }

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/drafts/r-111111"))
        .and(query_param("format", "minimal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "r-111111",
            "message": { "id": "gm-draft-resolved-1" }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/drafts/r-222222"))
        .and(query_param("format", "minimal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "r-222222",
            "message": { "id": "gm-draft-resolved-2" }
        })))
        .mount(&server)
        .await;

    Mock::given(method("DELETE"))
        .and(path_regex(r"^/gmail/v1/users/me/(messages|drafts)/.+$"))
        .respond_with(DeleteRecorder {
            calls: Arc::clone(&delete_calls),
            forbidden_path: Some("/gmail/v1/users/me/messages/gm-draft-resolved-2".to_string()),
        })
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let trash_col = pigeon_core::model::CollectionId::new_v7();
    store
        .upsert_collection(&pigeon_core::model::Collection {
            id: trash_col,
            account_id: account.id,
            remote_id: "TRASH".to_string(),
            display_name: "Trash".to_string(),
            kind: pigeon_core::model::CollectionKind::GmailLabel,
            system_role: Some(SystemRole::Trash),
            unread_threads: 0,
            total_threads: 0,
            imap_uid_validity: None,
            imap_uid_next: None,
            imap_highest_modseq: None,
            imap_min_synced_uid: None,
            path: Default::default(),
        })
        .expect("upsert trash");

    let seed_trashed_draft = |draft_id: &str| {
        let now = Utc::now();
        pigeon_store::IngestMessage {
            message: pigeon_core::model::Message {
                id: pigeon_core::model::MessageId::new_v7(),
                thread_id: pigeon_core::model::ThreadId::new_v7(),
                account_id: account.id,
                remote_id: draft_id.to_string(),
                rfc_message_id: Some(format!("<{draft_id}@draft.test>")),
                header_fingerprint: format!("fp-{draft_id}"),
                orphaned_at: None,
                in_reply_to: None,
                references: Vec::new(),
                from: vec![pigeon_core::model::EmailAddress::new(
                    None::<String>,
                    "alice@example.test",
                )],
                to: Vec::new(),
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: Vec::new(),
                subject: "Draft to purge".to_string(),
                novel_snippet: String::new(),
                plain_search_text: String::new(),
                sent_at: now,
                received_at: now,
                is_unread: false,
                is_starred: false,
                is_draft: true,
                is_optimistic_send: false,
                body_cache_state: pigeon_core::model::BodyCacheState::BodyCached,
                sanitized_html_relpath: None,
                quoted_html_relpath: None,
                raw_eml_relpath: None,
            },
            remote_thread_id: Some(format!("gt-{draft_id}")),
            collection_ids: vec![(trash_col, None)],
            attachments: Vec::new(),
            invite_links: Vec::new(),
        }
    };

    let tids = store
        .apply_mail_sync_batch(
            account.id,
            pigeon_store::MailSyncBatch {
                upserted_messages: vec![
                    seed_trashed_draft("r-111111"),
                    seed_trashed_draft("r-222222"),
                ],
                ..Default::default()
            },
        )
        .expect("seed trashed drafts");
    assert_eq!(tids.len(), 2);

    for tid in tids {
        store
            .delete_thread_forever(account.id, tid)
            .expect("queue delete forever");
    }

    let (dirty_tx, _dirty_rx) = async_channel::bounded(64);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.flush_outbox().await.expect("flush delete forever");
    wait_for_empty_mail_outbox(&store, account.id).await;

    let calls: Vec<String> = delete_calls.lock().await.drain(..).collect();
    assert!(
        !calls.iter().any(|p| p.contains("/messages/r-")),
        "DeleteForever must never call DELETE /messages/r-...: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|p| p == "/gmail/v1/users/me/messages/gm-draft-resolved-1"),
        "r-111111 must resolve to underlying message ID: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|p| p == "/gmail/v1/users/me/drafts/r-222222"),
        "403 on DELETE /messages/{{resolved}} must fall back to DELETE /drafts/r-222222: {calls:?}"
    );

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn gmail_live_sync_static_message_id_stays_separate_and_history_unspam_rejoins_with_remote_thread_id()
 {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.cc-unspam".to_string()));

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "alice@example.test",
            "historyId": "700"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "SPAM", "name": "SPAM", "type": "system" },
                { "id": "Label_1", "name": "FilterTag", "type": "user" }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [
                { "id": "gm-cc-1", "threadId": "gt-cc-1" },
                { "id": "gm-cc-2", "threadId": "gt-cc-2" },
                { "id": "gm-cc-3", "threadId": "gt-cc-3" },
                { "id": "gm-cc-4", "threadId": "gt-cc-4" },
                { "id": "gm-cc-5", "threadId": "gt-cc-5" },
                { "id": "gm-ooo-child", "threadId": "gt-ooo-child" },
                { "id": "gm-ooo-parent", "threadId": "gt-ooo-parent" },
                { "id": "gm-phish-labeled", "threadId": "gt-phish-labeled" },
                { "id": "gm-fp-reply", "threadId": "gt-fp-reply" },
                { "id": "gm-fp-solo", "threadId": "gt-fp-solo" }
            ]
        })))
        .mount(&server)
        .await;

    let msg_defs = [
        (
            "gm-cc-1",
            "gt-cc-1",
            vec!["INBOX"],
            "Notice 1",
            "<static@crosscert.example>",
            None,
            "1798180001000",
        ),
        (
            "gm-cc-2",
            "gt-cc-2",
            vec!["INBOX"],
            "Notice 2",
            "<static@crosscert.example>",
            None,
            "1798180002000",
        ),
        (
            "gm-cc-3",
            "gt-cc-3",
            vec!["INBOX"],
            "Notice 3",
            "<static@crosscert.example>",
            None,
            "1798180003000",
        ),
        (
            "gm-cc-4",
            "gt-cc-4",
            vec!["INBOX"],
            "Notice 4",
            "<static@crosscert.example>",
            None,
            "1798180004000",
        ),
        (
            "gm-cc-5",
            "gt-cc-5",
            vec!["INBOX"],
            "Notice 5",
            "<static@crosscert.example>",
            None,
            "1798180005000",
        ),
        (
            "gm-ooo-child",
            "gt-ooo-child",
            vec!["INBOX"],
            "Re: Deal",
            "<ooo-15@deal.test>",
            Some("<ooo-1@deal.test>"),
            "1798180020000",
        ),
        (
            "gm-ooo-parent",
            "gt-ooo-parent",
            vec!["INBOX"],
            "Deal",
            "<ooo-1@deal.test>",
            None,
            "1798180010000",
        ),
        (
            "gm-phish-labeled",
            "gt-phish-labeled",
            vec!["SPAM", "Label_1"],
            "Re: Deal",
            "<phish@evil.test>",
            Some("<ooo-1@deal.test>"),
            "1798180030000",
        ),
        (
            "gm-fp-reply",
            "gt-fp-reply",
            vec!["SPAM"],
            "Re: Deal",
            "<fp-reply@deal.test>",
            Some("<ooo-15@deal.test>"),
            "1798180040000",
        ),
        (
            "gm-fp-solo",
            "gt-fp-solo",
            vec!["SPAM"],
            "Solo Newsletter",
            "<fp-solo@news.test>",
            None,
            "1798180050000",
        ),
    ];

    for (id, tid, labels, subj, mid, irt, date_ms) in msg_defs {
        let mut headers = vec![
            json!({ "name": "From", "value": "sender@example.test" }),
            json!({ "name": "To", "value": "alice@example.test" }),
            json!({ "name": "Subject", "value": subj }),
            json!({ "name": "Message-ID", "value": mid }),
            json!({ "name": "Date", "value": "Fri, 25 Dec 2026 09:00:00 +0000" }),
        ];
        if let Some(in_reply_to) = irt {
            headers.push(json!({ "name": "In-Reply-To", "value": in_reply_to }));
        }
        Mock::given(method("GET"))
            .and(path(format!("/gmail/v1/users/me/messages/{id}")))
            .and(query_param("format", "full"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id,
                "threadId": tid,
                "labelIds": labels,
                "snippet": subj,
                "internalDate": date_ms,
                "payload": {
                    "mimeType": "text/plain",
                    "headers": headers,
                    "body": { "size": 4, "data": URL_SAFE_NO_PAD.encode("body") }
                }
            })))
            .mount(&server)
            .await;
    }

    // History delta un-spams gm-fp-reply and gm-fp-solo (simulating "Not spam" on Gmail Web).
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .and(query_param("startHistoryId", "700"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "historyId": "705",
            "history": [
                {
                    "id": "701",
                    "labelsRemoved": [
                        {
                            "message": { "id": "gm-fp-reply", "threadId": "gt-fp-reply", "labelIds": ["INBOX"] },
                            "labelIds": ["SPAM"]
                        },
                        {
                            "message": { "id": "gm-fp-solo", "threadId": "gt-fp-solo", "labelIds": ["INBOX"] },
                            "labelIds": ["SPAM"]
                        }
                    ],
                    "labelsAdded": [
                        {
                            "message": { "id": "gm-fp-reply", "threadId": "gt-fp-reply", "labelIds": ["INBOX"] },
                            "labelIds": ["INBOX"]
                        },
                        {
                            "message": { "id": "gm-fp-solo", "threadId": "gt-fp-solo", "labelIds": ["INBOX"] },
                            "labelIds": ["INBOX"]
                        }
                    ]
                }
            ]
        })))
        .mount(&server)
        .await;

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let inbox_initial = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("inbox initial");
    assert_eq!(
        inbox_initial.items.len(),
        6,
        "5 Crosscert messages must stay in 5 threads + 1 merged out-of-order Deal thread; SPAM+Label_1 must stay isolated"
    );
    let deal_tid = inbox_initial
        .items
        .iter()
        .find(|t| t.message_count == 2)
        .expect("merged Deal thread")
        .id;

    // Trigger history delta to un-spam gm-fp-reply and gm-fp-solo.
    handle.sync_now().await.expect("history sync");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let inbox_after = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("inbox after history");
    assert_eq!(inbox_after.items.len(), 7);
    let deal_after = inbox_after
        .items
        .iter()
        .find(|t| t.id == deal_tid)
        .expect("deal after unspam");
    assert_eq!(
        deal_after.message_count, 3,
        "un-spammed reply must rejoin Deal thread immediately on history sync"
    );
    let solo_after = inbox_after
        .items
        .iter()
        .find(|t| t.subject == "Solo Newsletter")
        .expect("solo unspammed thread");
    assert_eq!(
        solo_after.remote_thread_id.as_deref(),
        Some("gt-fp-solo"),
        "un-spammed standalone thread must retain its remote_thread_id"
    );

    let spam_after = store
        .list_folder_threads(
            FolderScope::Role(SystemRole::Spam),
            Some(account.id),
            20,
            None,
        )
        .expect("spam after");
    assert_eq!(
        spam_after.items.len(),
        1,
        "only SPAM+Label_1 phishing message must remain in Spam"
    );

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn gmail_trash_threads_preserves_unstored_sent_only_siblings_unless_trashing_sent_thread() {
    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> =
        Arc::new(StaticToken("ya29.trash-sent-filter".to_string()));
    let recorded = Arc::new(Mutex::new(Vec::<(String, String)>::new()));

    struct PathRecorder {
        calls: Arc<Mutex<Vec<(String, String)>>>,
    }
    impl Respond for PathRecorder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            if let Ok(mut guard) = self.calls.try_lock() {
                guard.push((req.method.to_string(), req.url.path().to_string()));
            }
            ResponseTemplate::new(200).set_body_json(json!({ "id": "ok" }))
        }
    }

    let older_ms = (Utc::now().timestamp_millis() - 3_600_000).to_string();
    let recent_ms = (Utc::now().timestamp_millis() - 60_000).to_string();

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/gt-inbox-with-sent"))
        .and(query_param("format", "minimal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gt-inbox-with-sent",
            "messages": [
                { "id": "gm-in-old", "threadId": "gt-inbox-with-sent", "labelIds": ["INBOX"], "internalDate": older_ms },
                { "id": "gm-in-sent-only", "threadId": "gt-inbox-with-sent", "labelIds": ["SENT"], "internalDate": older_ms },
                { "id": "gm-in-self-inbox", "threadId": "gt-inbox-with-sent", "labelIds": ["SENT", "INBOX"], "internalDate": older_ms },
                { "id": "gm-in-new", "threadId": "gt-inbox-with-sent", "labelIds": ["INBOX"], "internalDate": recent_ms }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/gt-sent-only"))
        .and(query_param("format", "minimal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gt-sent-only",
            "messages": [
                { "id": "gm-sent-old", "threadId": "gt-sent-only", "labelIds": ["SENT"], "internalDate": older_ms },
                { "id": "gm-sent-new", "threadId": "gt-sent-only", "labelIds": ["SENT"], "internalDate": recent_ms }
            ]
        })))
        .mount(&server)
        .await;

    for mid in [
        "gm-in-old",
        "gm-in-sent-only",
        "gm-in-self-inbox",
        "gm-in-new",
        "gm-sent-old",
        "gm-sent-new",
    ] {
        Mock::given(method("POST"))
            .and(path(format!("/gmail/v1/users/me/messages/{mid}/trash")))
            .respond_with(PathRecorder {
                calls: Arc::clone(&recorded),
            })
            .mount(&server)
            .await;
    }

    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "alice@example.test");
    let inbox_col = pigeon_core::model::CollectionId::new_v7();
    let sent_col = pigeon_core::model::CollectionId::new_v7();
    let all_mail_col = pigeon_core::model::CollectionId::new_v7();
    let trash_col = pigeon_core::model::CollectionId::new_v7();
    for (id, remote_id, name, role) in [
        (inbox_col, "INBOX", "Inbox", Some(SystemRole::Inbox)),
        (sent_col, "SENT", "Sent", Some(SystemRole::Sent)),
        (
            all_mail_col,
            "ALL_MAIL",
            "All Mail",
            Some(SystemRole::AllMail),
        ),
        (trash_col, "TRASH", "Trash", Some(SystemRole::Trash)),
    ] {
        store
            .upsert_collection(&pigeon_core::model::Collection {
                id,
                account_id: account.id,
                remote_id: remote_id.to_string(),
                display_name: name.to_string(),
                kind: pigeon_core::model::CollectionKind::GmailLabel,
                system_role: role,
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: Default::default(),
            })
            .expect("upsert col");
    }

    let seed_msg = |remote_id: &str,
                    rtid: &str,
                    from: &str,
                    subj: &str,
                    cols: Vec<pigeon_core::model::CollectionId>| {
        let now = Utc::now();
        pigeon_store::IngestMessage {
            message: pigeon_core::model::Message {
                id: pigeon_core::model::MessageId::new_v7(),
                thread_id: pigeon_core::model::ThreadId::new_v7(),
                account_id: account.id,
                remote_id: remote_id.to_string(),
                rfc_message_id: Some(format!("<{remote_id}@trash-sent.test>")),
                header_fingerprint: format!("fp-{remote_id}"),
                orphaned_at: None,
                in_reply_to: None,
                references: Vec::new(),
                from: vec![pigeon_core::model::EmailAddress::new(None::<String>, from)],
                to: vec![pigeon_core::model::EmailAddress::new(
                    None::<String>,
                    "bob@example.test",
                )],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: Vec::new(),
                subject: subj.to_string(),
                novel_snippet: subj.to_string(),
                plain_search_text: subj.to_string(),
                sent_at: now - chrono::Duration::minutes(1),
                received_at: now - chrono::Duration::minutes(1),
                is_unread: false,
                is_starred: false,
                is_draft: false,
                is_optimistic_send: false,
                body_cache_state: pigeon_core::model::BodyCacheState::BodyCached,
                sanitized_html_relpath: None,
                quoted_html_relpath: None,
                raw_eml_relpath: None,
            },
            remote_thread_id: Some(rtid.to_string()),
            collection_ids: cols.into_iter().map(|c| (c, None)).collect(),
            attachments: Vec::new(),
            invite_links: Vec::new(),
        }
    };

    store
        .apply_mail_sync_batch(
            account.id,
            pigeon_store::MailSyncBatch {
                upserted_messages: vec![
                    seed_msg(
                        "gm-in-new",
                        "gt-inbox-with-sent",
                        "bob@example.test",
                        "Inbox Thread",
                        vec![inbox_col, all_mail_col],
                    ),
                    seed_msg(
                        "gm-sent-new",
                        "gt-sent-only",
                        "alice@example.test",
                        "Sent Only Thread",
                        vec![sent_col, all_mail_col],
                    ),
                ],
                ..Default::default()
            },
        )
        .expect("seed threads");

    let inbox_tid = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("list inbox")
        .items[0]
        .id;
    let sent_tid = store
        .list_folder_threads(
            FolderScope::Role(SystemRole::Sent),
            Some(account.id),
            20,
            None,
        )
        .expect("list sent")
        .items[0]
        .id;

    store
        .move_to_trash(account.id, inbox_tid)
        .expect("trash inbox");
    store
        .move_to_trash(account.id, sent_tid)
        .expect("trash sent");

    let (dirty_tx, _dirty_rx) = async_channel::bounded(64);
    let driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: Some(Box::new(driver)),
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.flush_outbox().await.expect("flush outbox");
    wait_for_empty_mail_outbox(&store, account.id).await;

    let trashed_paths: std::collections::BTreeSet<String> = recorded
        .lock()
        .await
        .iter()
        .filter(|(m, p)| m == "POST" && p.ends_with("/trash"))
        .map(|(_, p)| p.clone())
        .collect();

    assert_eq!(
        trashed_paths,
        [
            "/gmail/v1/users/me/messages/gm-in-new/trash",
            "/gmail/v1/users/me/messages/gm-in-old/trash",
            "/gmail/v1/users/me/messages/gm-in-self-inbox/trash",
            "/gmail/v1/users/me/messages/gm-sent-new/trash",
            "/gmail/v1/users/me/messages/gm-sent-old/trash",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        "trashing an Inbox thread must keep unstored SENT-only replies intact while trashing a Sent-only thread covers its older Sent siblings"
    );

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn gmail_not_spam_undo_only_mutates_spam_message_and_isolates_threads() {
    use pigeon_core::model::{Collection, CollectionId, ThreadId};
    use wiremock::Respond;

    struct BatchModifyRecorder {
        calls: Arc<Mutex<Vec<(String, String, serde_json::Value)>>>,
    }
    impl Respond for BatchModifyRecorder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let body: serde_json::Value =
                serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
            if let Ok(mut guard) = self.calls.try_lock() {
                guard.push((req.method.to_string(), req.url.path().to_string(), body));
            }
            ResponseTemplate::new(204)
        }
    }

    for spam_is_older in [false, true] {
        for wait_for_send in [false, true] {
            let server = MockServer::start().await;
            let token: Arc<dyn BearerTokenProvider> =
                Arc::new(StaticToken("ya29.not-spam-undo".to_string()));
            let recorded = Arc::new(Mutex::new(Vec::<(String, String, serde_json::Value)>::new()));

            Mock::given(method("POST"))
                .and(path("/gmail/v1/users/me/messages/batchModify"))
                .respond_with(BatchModifyRecorder {
                    calls: recorded.clone(),
                })
                .mount(&server)
                .await;

            // Unstored Inbox sibling in the same Gmail thread proves MoveThreads(+SPAM, -INBOX)
            // never expands unstored Inbox siblings into SPAM.
            Mock::given(method("GET"))
                .and(path("/gmail/v1/users/me/threads/gt-undo"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "gt-undo",
                    "messages": [
                        { "id": "gm-parent", "threadId": "gt-undo", "labelIds": ["INBOX"], "internalDate": "1766000000000" },
                        { "id": "gm-spam", "threadId": "gt-undo", "labelIds": ["INBOX"], "internalDate": "1766000005000" },
                        { "id": "gm-unstored-inbox", "threadId": "gt-undo", "labelIds": ["INBOX"], "internalDate": "1765999000000" }
                    ]
                })))
                .mount(&server)
                .await;

            let (store, _dir) = open_test_store();
            let account = seed_google_api_account(&store, "alice@example.test");
            let inbox_id = CollectionId::new_v7();
            let spam_id = CollectionId::new_v7();
            for (id, remote_id, name, role) in [
                (inbox_id, "INBOX", "Inbox", SystemRole::Inbox),
                (spam_id, "SPAM", "Spam", SystemRole::Spam),
            ] {
                store
                    .upsert_collection(&Collection {
                        id,
                        account_id: account.id,
                        remote_id: remote_id.to_string(),
                        display_name: name.to_string(),
                        kind: CollectionKind::GmailLabel,
                        system_role: Some(role),
                        unread_threads: 0,
                        total_threads: 0,
                        imap_uid_validity: None,
                        imap_uid_next: None,
                        imap_highest_modseq: None,
                        imap_min_synced_uid: None,
                        path: Default::default(),
                    })
                    .expect("upsert collection");
            }

            let base_ms = 1_766_000_000_000i64;
            let (parent_ms, spam_ms, inbox_subj, spam_subj) = if spam_is_older {
                (base_ms + 5_000, base_ms, "Re: Plan", "Plan")
            } else {
                (base_ms, base_ms + 5_000, "Plan", "Re: Plan")
            };

            let make_msg = |remote: &str,
                            subject: &str,
                            sent_ms: i64,
                            rfc_id: &str,
                            in_reply_to: Option<&str>,
                            col_id: CollectionId| {
                let ts = chrono::DateTime::from_timestamp_millis(sent_ms).expect("ts");
                pigeon_store::IngestMessage {
                    message: pigeon_core::model::Message {
                        id: pigeon_core::model::MessageId::new_v7(),
                        thread_id: ThreadId::new_v7(),
                        account_id: account.id,
                        remote_id: remote.to_string(),
                        rfc_message_id: Some(rfc_id.to_string()),
                        header_fingerprint: format!("fp-{remote}"),
                        orphaned_at: None,
                        in_reply_to: in_reply_to.map(str::to_string),
                        references: in_reply_to.map(|r| vec![r.to_string()]).unwrap_or_default(),
                        from: vec![EmailAddress::new(None::<String>, "bob@example.test")],
                        to: vec![EmailAddress::new(None::<String>, "alice@example.test")],
                        cc: Vec::new(),
                        bcc: Vec::new(),
                        reply_to: Vec::new(),
                        subject: subject.to_string(),
                        novel_snippet: subject.to_string(),
                        plain_search_text: subject.to_string(),
                        sent_at: ts,
                        received_at: ts,
                        is_unread: false,
                        is_starred: false,
                        is_draft: false,
                        is_optimistic_send: false,
                        body_cache_state: pigeon_core::model::BodyCacheState::BodyCached,
                        sanitized_html_relpath: None,
                        quoted_html_relpath: None,
                        raw_eml_relpath: None,
                    },
                    remote_thread_id: Some("gt-undo".to_string()),
                    collection_ids: vec![(col_id, None)],
                    attachments: Vec::new(),
                    invite_links: Vec::new(),
                }
            };

            let (parent_msg, spam_msg) = if spam_is_older {
                (
                    make_msg(
                        "gm-parent",
                        inbox_subj,
                        parent_ms,
                        "<reply@example.test>",
                        Some("<root@example.test>"),
                        inbox_id,
                    ),
                    make_msg(
                        "gm-spam",
                        spam_subj,
                        spam_ms,
                        "<root@example.test>",
                        None,
                        spam_id,
                    ),
                )
            } else {
                (
                    make_msg(
                        "gm-parent",
                        inbox_subj,
                        parent_ms,
                        "<root@example.test>",
                        None,
                        inbox_id,
                    ),
                    make_msg(
                        "gm-spam",
                        spam_subj,
                        spam_ms,
                        "<reply@example.test>",
                        Some("<root@example.test>"),
                        spam_id,
                    ),
                )
            };

            store
                .apply_mail_sync_batch(
                    account.id,
                    pigeon_store::MailSyncBatch {
                        upserted_messages: vec![parent_msg, spam_msg],
                        ..Default::default()
                    },
                )
                .expect("seed gmail pair");

            let spam_tid = store
                .list_folder_threads(
                    FolderScope::Role(SystemRole::Spam),
                    Some(account.id),
                    20,
                    None,
                )
                .expect("spam before")
                .items[0]
                .id;

            let outcome = store
                .set_thread_spam(account.id, spam_tid, false)
                .expect("not spam");
            assert_eq!(outcome.affected_message_ids.len(), 1);

            if !wait_for_send {
                assert!(
                    store
                        .cancel_waiting_mutation(outcome.mutation_id)
                        .expect("cancel offline not-spam")
                );
            } else {
                let (dirty_tx, _dirty_rx) = async_channel::bounded(64);
                let driver = GmailApiDriver::new(
                    token,
                    GmailApiConfig::default()
                        .with_base_url(server.uri())
                        .with_http_config(fast_http_config()),
                )
                .expect("driver");
                let (handle, join) = AccountCoordinator::spawn_connection(
                    account.id,
                    CoordinatorConnection {
                        driver: Some(Box::new(driver)),
                        calendar: None,
                        forgets_sync_cursor: false,
                    },
                    Arc::new(PimStoreMailAdapter::new(store.clone())),
                    dirty_tx,
                    fast_coordinator_config(),
                );

                handle.flush_outbox().await.expect("flush not-spam");
                wait_for_empty_mail_outbox(&store, account.id).await;
                recorded.lock().await.clear();

                store
                    .move_messages(
                        account.id,
                        outcome.affected_message_ids,
                        spam_id,
                        Some(inbox_id),
                    )
                    .expect("post-send undo move_messages");
                handle.flush_outbox().await.expect("flush undo");
                wait_for_empty_mail_outbox(&store, account.id).await;

                let undo_calls: Vec<_> = recorded.lock().await.drain(..).collect();
                assert_eq!(
                    undo_calls.len(),
                    1,
                    "expected 1 batchModify: {undo_calls:?}"
                );
                assert_eq!(undo_calls[0].2["ids"], json!(["gm-spam"]));
                assert_eq!(undo_calls[0].2["addLabelIds"], json!(["SPAM"]));
                assert_eq!(undo_calls[0].2["removeLabelIds"], json!(["INBOX"]));

                handle.shutdown().await.expect("shutdown");
                join.await.expect("join");
            }

            let inbox_after = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(account.id),
                    filter_mode: InboxFilterMode::ActiveOnly,
                    limit: 20,
                    cursor: None,
                })
                .expect("inbox after undo");
            let spam_after = store
                .list_folder_threads(
                    FolderScope::Role(SystemRole::Spam),
                    Some(account.id),
                    20,
                    None,
                )
                .expect("spam after undo");

            assert_eq!(inbox_after.items.len(), 1);
            assert_eq!(inbox_after.items[0].message_count, 1);
            assert_eq!(inbox_after.items[0].subject, inbox_subj);
            assert_eq!(spam_after.items.len(), 1);
            assert_eq!(spam_after.items[0].message_count, 1);
            assert_eq!(spam_after.items[0].subject, spam_subj);
            assert_ne!(inbox_after.items[0].id, spam_after.items[0].id);
        }
    }
}

#[tokio::test]
async fn gmail_format_full_classifies_cid_attachments_vs_referenced_inline_images_and_nameless_inline_parts()
 {
    let server = MockServer::start().await;
    let (store, _dir) = open_test_store();
    let account = seed_google_api_account(&store, "me@example.com");

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "emailAddress": "me@example.com",
            "messagesTotal": 2,
            "threadsTotal": 2,
            "historyId": "200"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "SENT", "name": "SENT", "type": "system" }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "messages": [
                { "id": "gm-xltx", "threadId": "gt-xltx" },
                { "id": "gm-sig-only", "threadId": "gt-sig-only" }
            ]
        })))
        .mount(&server)
        .await;

    let html_mixed = URL_SAFE_NO_PAD.encode(
        b"<p>Label template attached.</p><img src=\"cid:logo123\"><img src=\"cid:image1\">",
    );
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/gm-xltx"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gm-xltx",
            "threadId": "gt-xltx",
            "labelIds": ["INBOX", "UNREAD"],
            "snippet": "Label template attached.",
            "internalDate": "1766998800000",
            "payload": {
                "partId": "",
                "mimeType": "multipart/mixed",
                "headers": [
                    { "name": "From", "value": "Sender <sender@example.com>" },
                    { "name": "To", "value": "me@example.com" },
                    { "name": "Subject", "value": "[Archive/Files] 팁스 과제 구입품 라벨_A4 6칸.xltx" },
                    { "name": "Date", "value": "Tue, 29 Dec 2026 09:00:00 +0000" },
                    { "name": "Message-ID", "value": "<gm-xltx@example.com>" }
                ],
                "parts": [
                    {
                        "partId": "0",
                        "mimeType": "text/html",
                        "filename": "",
                        "headers": [
                            { "name": "Content-Type", "value": "text/html; charset=UTF-8" }
                        ],
                        "body": { "size": 76, "data": html_mixed }
                    },
                    {
                        "partId": "1",
                        "mimeType": "application/vnd.openxmlformats-officedocument.spreadsheetml.template",
                        "filename": "팁스 과제 구입품 라벨_A4 6칸.xltx",
                        "headers": [
                            { "name": "Content-Disposition", "value": "attachment; filename=\"팁스 과제 구입품 라벨_A4 6칸.xltx\"" },
                            { "name": "Content-ID", "value": "<f_my6zbqbu0>" },
                            { "name": "X-Attachment-Id", "value": "f_my6zbqbu0" }
                        ],
                        "body": { "attachmentId": "att-xltx", "size": 14320 }
                    },
                    {
                        "partId": "2",
                        "mimeType": "image/png",
                        "filename": "logo.png",
                        "headers": [
                            { "name": "Content-Disposition", "value": "inline; filename=\"logo.png\"" },
                            { "name": "Content-ID", "value": "<logo123>" }
                        ],
                        "body": { "attachmentId": "att-logo", "size": 512 }
                    },
                    {
                        "partId": "3",
                        "mimeType": "image/png",
                        "filename": "",
                        "headers": [
                            { "name": "Content-Disposition", "value": "inline" },
                            { "name": "Content-ID", "value": "<image1>" }
                        ],
                        "body": { "attachmentId": "att-paste", "size": 1024 }
                    },
                    {
                        "partId": "4",
                        "mimeType": "image/jpeg",
                        "filename": "photo.jpg",
                        "headers": [
                            { "name": "Content-Disposition", "value": "attachment; filename=\"photo.jpg\"" },
                            { "name": "Content-ID", "value": "<f_photo1>" }
                        ],
                        "body": { "attachmentId": "att-photo", "size": 8192 }
                    }
                ]
            }
        })))
        .mount(&server)
        .await;

    let html_sig_only = URL_SAFE_NO_PAD.encode(b"<p>Thanks!</p><img src=\"cid:sig-logo\">");
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/gm-sig-only"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "gm-sig-only",
            "threadId": "gt-sig-only",
            "labelIds": ["INBOX"],
            "snippet": "Thanks!",
            "internalDate": "1766998700000",
            "payload": {
                "partId": "",
                "mimeType": "multipart/related",
                "headers": [
                    { "name": "From", "value": "Colleague <colleague@example.com>" },
                    { "name": "To", "value": "me@example.com" },
                    { "name": "Subject", "value": "Signature logo only" },
                    { "name": "Date", "value": "Tue, 29 Dec 2026 08:58:00 +0000" },
                    { "name": "Message-ID", "value": "<gm-sig-only@example.com>" }
                ],
                "parts": [
                    {
                        "partId": "0",
                        "mimeType": "text/html",
                        "filename": "",
                        "headers": [
                            { "name": "Content-Type", "value": "text/html; charset=UTF-8" }
                        ],
                        "body": { "size": 37, "data": html_sig_only }
                    },
                    {
                        "partId": "1",
                        "mimeType": "image/png",
                        "filename": "algorix.png",
                        "headers": [
                            { "name": "Content-Disposition", "value": "inline; filename=\"algorix.png\"" },
                            { "name": "Content-ID", "value": "<sig-logo>" }
                        ],
                        "body": { "attachmentId": "att-sig", "size": 256 }
                    }
                ]
            }
        })))
        .mount(&server)
        .await;

    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let driver = GmailApiDriver::new(
        Arc::new(StaticToken("tok".to_string())),
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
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
        dirty_tx,
        fast_coordinator_config(),
    );

    handle.sync_now().await.expect("sync now");
    wait_for_sync_idle(&dirty_rx, account.id).await;

    let threads = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 10,
            cursor: None,
        })
        .expect("list threads");
    assert_eq!(threads.items.len(), 2);

    let xltx_thread = threads
        .items
        .iter()
        .find(|t| t.subject.contains("팁스 과제"))
        .expect("xltx thread");
    assert!(xltx_thread.has_attachments);

    let xltx_detail = store
        .get_thread_detail(xltx_thread.id)
        .expect("detail")
        .expect("exists");
    let xltx = xltx_detail
        .attachments
        .iter()
        .find(|a| a.filename == "팁스 과제 구입품 라벨_A4 6칸.xltx")
        .expect("xltx attachment");
    assert!(!xltx.is_inline);
    assert_eq!(xltx.content_id.as_deref(), Some("f_my6zbqbu0"));

    let logo = xltx_detail
        .attachments
        .iter()
        .find(|a| a.filename == "logo.png")
        .expect("logo attachment");
    assert!(logo.is_inline);

    let nameless_inline = xltx_detail
        .attachments
        .iter()
        .find(|a| a.content_id.as_deref() == Some("image1"))
        .expect("nameless inline cid image preserved");
    assert!(nameless_inline.is_inline);
    assert!(
        nameless_inline.filename.ends_with(".png"),
        "{}",
        nameless_inline.filename
    );

    let photo = xltx_detail
        .attachments
        .iter()
        .find(|a| a.filename == "photo.jpg")
        .expect("unreferenced photo attachment");
    assert!(!photo.is_inline);

    let sig_thread = threads
        .items
        .iter()
        .find(|t| t.subject == "Signature logo only")
        .expect("sig thread");
    assert!(!sig_thread.has_attachments);

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn gmail_skips_protocol_and_unnamed_inline_parts_without_shifting_attachment_downloads() {
    use pigeon_connector::driver::RemoteAttachmentRef;
    use pigeon_core::model::{HydrationMode, RemoteMessageRef};

    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.bounce".to_string()));
    let pdf_bytes = b"%PDF-1.7 real report bytes".to_vec();
    let full_calls = Arc::new(AtomicUsize::new(0));
    let full_calls_bg = Arc::clone(&full_calls);

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m-bounce"))
        .and(query_param("format", "full"))
        .respond_with(move |_req: &Request| {
            let n = full_calls_bg.fetch_add(1, Ordering::SeqCst);
            let att_id = if n == 0 {
                "att-stale-pdf"
            } else {
                "att-fresh-pdf"
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "m-bounce",
                "threadId": "t-bounce",
                "labelIds": ["INBOX"],
                "payload": {
                    "partId": "",
                    "mimeType": "multipart/mixed",
                    "headers": [
                        { "name": "From", "value": "mailer-daemon@example.test" },
                        { "name": "To", "value": "alice@example.test" },
                        { "name": "Subject", "value": "Delivery Status Notification" },
                        { "name": "Message-ID", "value": "<m-bounce@example.test>" }
                    ],
                    "parts": [
                        {
                            "partId": "0",
                            "mimeType": "text/plain",
                            "body": { "size": 12, "data": URL_SAFE_NO_PAD.encode(b"Bounce body.") }
                        },
                        {
                            "partId": "1",
                            "mimeType": "message/delivery-status",
                            "filename": "",
                            "body": { "size": 24, "data": URL_SAFE_NO_PAD.encode(b"Action: failed\r\nStatus: 5") }
                        },
                        {
                            "partId": "2",
                            "mimeType": "application/pgp-signature",
                            "filename": "signature.asc",
                            "headers": [
                                { "name": "Content-Disposition", "value": "attachment; filename=\"signature.asc\"" }
                            ],
                            "body": { "size": 18, "data": URL_SAFE_NO_PAD.encode(b"-----BEGIN PGP----") }
                        },
                        {
                            "partId": "3",
                            "mimeType": "image/png",
                            "filename": "",
                            "body": { "size": 16, "data": URL_SAFE_NO_PAD.encode(b"\x89PNG\r\n\x1a\nunnamed!") }
                        },
                        {
                            "partId": "4",
                            "mimeType": "application/pdf",
                            "filename": "report.pdf",
                            "headers": [
                                { "name": "Content-Disposition", "value": "attachment; filename=\"report.pdf\"" }
                            ],
                            "body": { "size": 26, "attachmentId": att_id }
                        }
                    ]
                }
            }))
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(
            "/gmail/v1/users/me/messages/m-bounce/attachments/att-stale-pdf",
        ))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": { "code": 404, "message": "Attachment not found" }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(
            "/gmail/v1/users/me/messages/m-bounce/attachments/att-fresh-pdf",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "size": pdf_bytes.len(),
            "data": URL_SAFE_NO_PAD.encode(&pdf_bytes)
        })))
        .mount(&server)
        .await;

    let mut driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");

    let msg_ref = RemoteMessageRef {
        remote_id: "m-bounce".to_string(),
        remote_thread_id: None,
        collection_remote_id: None,
        imap_uid: None,
    };
    let payload = driver
        .hydrate_message(&msg_ref, HydrationMode::FullRawMime)
        .await
        .expect("hydrate bounce message");

    assert_eq!(payload.deferred_attachments.len(), 1);
    let report = &payload.deferred_attachments[0];
    assert_eq!(report.filename, "report.pdf");
    assert!(
        report.remote_part_id.contains("#4|0|"),
        "expected unshifted ordinal 0 for part 4, got {}",
        report.remote_part_id
    );

    let fetched = driver
        .fetch_attachment(
            &msg_ref,
            &RemoteAttachmentRef {
                part_id: report.remote_part_id.clone(),
                filename: report.filename.clone(),
            },
        )
        .await
        .expect("refresh stale report.pdf attachment");

    assert_eq!(fetched.bytes, pdf_bytes);
    assert!(fetched.remote_attachment_id.contains("att-fresh-pdf"));
    assert_eq!(full_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn gmail_inline_part_downloads_exact_bytes_and_fails_closed_when_missing() {
    use pigeon_connector::driver::RemoteAttachmentRef;
    use pigeon_core::model::{HydrationMode, RemoteMessageRef};

    let server = MockServer::start().await;
    let token: Arc<dyn BearerTokenProvider> = Arc::new(StaticToken("ya29.inline".to_string()));
    let notes_bytes = b"inline note attachment bytes".to_vec();
    let badge_bytes = b"\x89PNG\r\n\x1a\nbadge-bytes".to_vec();
    let pdf_bytes = b"%PDF-1.7 separate report bytes".to_vec();

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m-inline-parts"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "m-inline-parts",
            "threadId": "t-inline-parts",
            "labelIds": ["INBOX"],
            "payload": {
                "partId": "",
                "mimeType": "multipart/mixed",
                "headers": [
                    { "name": "From", "value": "sender@example.test" },
                    { "name": "To", "value": "alice@example.test" },
                    { "name": "Subject", "value": "Inline data parts" },
                    { "name": "Message-ID", "value": "<m-inline-parts@example.test>" }
                ],
                "parts": [
                    {
                        "partId": "0",
                        "mimeType": "text/html",
                        "body": {
                            "size": 36,
                            "data": URL_SAFE_NO_PAD.encode(b"<p>Hi <img src=\"cid:badge-cid\"></p>")
                        }
                    },
                    {
                        "partId": "1",
                        "mimeType": "text/plain",
                        "filename": "notes.txt",
                        "headers": [
                            { "name": "Content-Disposition", "value": "attachment; filename=\"notes.txt\"" }
                        ],
                        "body": {
                            "size": notes_bytes.len(),
                            "data": URL_SAFE_NO_PAD.encode(&notes_bytes)
                        }
                    },
                    {
                        "partId": "2",
                        "mimeType": "image/png",
                        "filename": "",
                        "headers": [
                            { "name": "Content-ID", "value": "<badge-cid>" }
                        ],
                        "body": {
                            "size": badge_bytes.len(),
                            "data": URL_SAFE_NO_PAD.encode(&badge_bytes)
                        }
                    },
                    {
                        "partId": "3",
                        "mimeType": "application/pdf",
                        "filename": "report.pdf",
                        "headers": [
                            { "name": "Content-Disposition", "value": "attachment; filename=\"report.pdf\"" }
                        ],
                        "body": { "size": pdf_bytes.len(), "attachmentId": "att-pdf" }
                    }
                ]
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m-pdf-only"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "m-pdf-only",
            "threadId": "t-pdf-only",
            "labelIds": ["INBOX"],
            "payload": {
                "partId": "",
                "mimeType": "multipart/mixed",
                "headers": [
                    { "name": "From", "value": "sender@example.test" },
                    { "name": "To", "value": "alice@example.test" },
                    { "name": "Subject", "value": "Only PDF" },
                    { "name": "Message-ID", "value": "<m-pdf-only@example.test>" }
                ],
                "parts": [
                    {
                        "partId": "0",
                        "mimeType": "text/plain",
                        "body": { "size": 5, "data": URL_SAFE_NO_PAD.encode(b"Hello") }
                    },
                    {
                        "partId": "2",
                        "mimeType": "application/pdf",
                        "filename": "report.pdf",
                        "headers": [
                            { "name": "Content-Disposition", "value": "attachment; filename=\"report.pdf\"" }
                        ],
                        "body": { "size": pdf_bytes.len(), "attachmentId": "att-only-pdf" }
                    }
                ]
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(
            "/gmail/v1/users/me/messages/m-pdf-only/attachments/att-only-pdf",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "size": pdf_bytes.len(),
            "data": URL_SAFE_NO_PAD.encode(&pdf_bytes)
        })))
        .expect(0)
        .mount(&server)
        .await;

    let mut driver = GmailApiDriver::new(
        token,
        GmailApiConfig::default()
            .with_base_url(server.uri())
            .with_http_config(fast_http_config()),
    )
    .expect("driver");

    let msg_ref = RemoteMessageRef {
        remote_id: "m-inline-parts".to_string(),
        remote_thread_id: None,
        collection_remote_id: None,
        imap_uid: None,
    };
    let payload = driver
        .hydrate_message(&msg_ref, HydrationMode::FullRawMime)
        .await
        .expect("hydrate inline parts message");
    assert_eq!(payload.deferred_attachments.len(), 3);

    let notes = payload
        .deferred_attachments
        .iter()
        .find(|a| a.filename == "notes.txt")
        .expect("named body.data attachment");
    assert!(!notes.is_inline);
    assert!(notes.remote_part_id.contains(":__inline_part__#1|0|"));

    let badge = payload
        .deferred_attachments
        .iter()
        .find(|a| a.content_id.as_deref() == Some("badge-cid"))
        .expect("cid body.data inline image");
    assert!(badge.is_inline);
    assert!(badge.remote_part_id.contains(":__inline_part__#2|1|"));

    let notes_fetched = driver
        .fetch_attachment(
            &msg_ref,
            &RemoteAttachmentRef {
                part_id: notes.remote_part_id.clone(),
                filename: notes.filename.clone(),
            },
        )
        .await
        .expect("fetch named inline part");
    assert_eq!(notes_fetched.bytes, notes_bytes);

    let badge_fetched = driver
        .fetch_attachment(
            &msg_ref,
            &RemoteAttachmentRef {
                part_id: badge.remote_part_id.clone(),
                filename: badge.filename.clone(),
            },
        )
        .await
        .expect("fetch cid inline part");
    assert_eq!(badge_fetched.bytes, badge_bytes);

    let missing_err = driver
        .fetch_attachment(
            &msg_ref,
            &RemoteAttachmentRef {
                part_id: "gmail:m-inline-parts:__inline_part__#99|0|128|image/png|".to_string(),
                filename: "attachment-99.png".to_string(),
            },
        )
        .await
        .expect_err("missing inline part id must fail closed");
    assert!(matches!(missing_err, ConnectorError::Refused(_)));

    let pdf_only_ref = RemoteMessageRef {
        remote_id: "m-pdf-only".to_string(),
        remote_thread_id: None,
        collection_remote_id: None,
        imap_uid: None,
    };
    let wrong_file_err = driver
        .fetch_attachment(
            &pdf_only_ref,
            &RemoteAttachmentRef {
                part_id: "gmail:m-pdf-only:__inline_part__#1|0|16|image/png|".to_string(),
                filename: "attachment-1.png".to_string(),
            },
        )
        .await
        .expect_err("stale inline part must not fall back to the only other attachment");
    assert!(matches!(wrong_file_err, ConnectorError::Refused(_)));
}

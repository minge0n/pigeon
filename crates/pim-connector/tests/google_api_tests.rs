use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{TimeZone, Utc};
use pim_connector::coordinator::{
    AccountCoordinator, CoordinatorCalendar, CoordinatorConfig, CoordinatorConnection,
};
use pim_connector::driver::{AccountSyncDriver, ConnectorError, RemoteSearchQuery};
use pim_connector::google_api::{
    GMAIL_ALL_MAIL_REMOTE_ID, GmailApiConfig, GmailApiDriver, GoogleCalendarApiConfig,
    GoogleCalendarConnector, GoogleHttpConfig,
};
use pim_connector::google_cal_oauth::BearerTokenProvider;
use pim_connector::{
    PimStoreCalendarAdapter, PimStoreMailAdapter, ProbeFailure, ProbeService, ProbeTimeouts,
    verify_google_oauth_account_for_services_with_endpoints,
};
use pim_core::ical::read_event_alarms;
use pim_core::model::{
    Account, AccountId, AccountSettings, CalendarCapabilities, CalendarEvent, CollectionKind,
    DirtyEvent, EmailAddress, EventId, EventStatus, GoogleSignInServices, InboxFilterMode,
    ProviderCapabilities, ProviderKind, RecurrenceScope, RsvpStatus, SyncCursor, SyncState,
    SystemRole,
};
use pim_core::recurrence::{EventSeries, OccurrenceWindow};
use pim_store::{
    CalendarRangeQuery, CalendarRsvpRequest, CalendarSeriesKey, DraftSaveRequest,
    MemoryCredentialVault, PimStore, SendHoldRequest, StoreConfig, StoreError, ThreadListQuery,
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
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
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
    let client = pim_connector::google_api::GmailApiClient::new(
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
        .and(path("/gmail/v1/users/me/threads/gt-1/modify"))
        .respond_with(RecordingResponder {
            calls: Arc::clone(&recorded),
            status: 200,
            body: json!({ "id": "gt-1" }),
        })
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/threads/gt-1/trash"))
        .respond_with(RecordingResponder {
            calls: Arc::clone(&recorded),
            status: 200,
            body: json!({ "id": "gt-1" }),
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
            && p == "/gmail/v1/users/me/threads/gt-1/modify"
            && b["removeLabelIds"] == json!(["INBOX"])
    }));
    assert!(calls.iter().any(|(m, p, b)| {
        m == "POST"
            && p == "/gmail/v1/users/me/threads/gt-1/modify"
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
                display_tz: pim_core::ical::Tz::UTC,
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
        display_tz: pim_core::ical::Tz::UTC,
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
                    pim_core::model::CalendarSeriesMember {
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

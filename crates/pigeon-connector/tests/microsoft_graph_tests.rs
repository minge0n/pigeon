use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{TimeZone, Utc};
use pigeon_connector::cal_store_adapter::PimStoreCalendarAdapter;
use pigeon_connector::coordinator::{
    AccountCoordinator, CoordinatorCalendar, CoordinatorConfig, CoordinatorConnection,
};
use pigeon_connector::driver::{ConnectorError, RemoteSearchQuery};
use pigeon_connector::google_cal_oauth::BearerTokenProvider;
use pigeon_connector::microsoft_graph::oauth::pkce_s256_challenge;
use pigeon_connector::microsoft_graph::{
    MicrosoftGraphCalendarConfig, MicrosoftGraphCalendarConnector, MicrosoftGraphMailConfig,
    MicrosoftGraphMailDriver, MicrosoftOAuthClientConfig, MicrosoftOAuthScopes,
    MicrosoftOAuthTokenSource, fetch_microsoft_userinfo_from, start_microsoft_loopback_flow,
};
use pigeon_connector::store_adapter::PimStoreMailAdapter;
use pigeon_core::markdown_mime::{ComposeMode, MarkdownComposeRequest, compile_markdown_to_mime};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, CalendarCapabilities, CalendarEvent, DirtyEvent,
    EmailAddress, EventId, EventStatus, InboxFilterMode, ProviderCapabilities, ProviderKind,
    RecurrenceScope, RsvpStatus, SyncCursor, SyncState, SystemRole,
};
use pigeon_core::recurrence::{EventSeries, OccurrenceWindow};
use pigeon_store::{
    CalendarRangeQuery, CalendarRsvpRequest, CalendarSeriesKey, DraftSaveRequest,
    MemoryCredentialVault, PimStore, SendHoldRequest, StoreConfig, StoreError, ThreadListQuery,
    parse_search_query,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;
use url::{Url, form_urlencoded};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};
use zeroize::Zeroizing;

struct StaticTokenProvider(String);

#[async_trait]
impl BearerTokenProvider for StaticTokenProvider {
    async fn bearer_token(&self) -> Result<Zeroizing<String>, ConnectorError> {
        Ok(Zeroizing::new(self.0.clone()))
    }

    async fn invalidate_and_refresh(&self) -> Result<Zeroizing<String>, ConnectorError> {
        Ok(Zeroizing::new(self.0.clone()))
    }
}

struct RotatingMockTokenProvider {
    tokens: Mutex<Vec<String>>,
}

impl RotatingMockTokenProvider {
    fn new(tokens: Vec<&str>) -> Self {
        Self {
            tokens: Mutex::new(tokens.into_iter().rev().map(str::to_string).collect()),
        }
    }
}

#[async_trait]
impl BearerTokenProvider for RotatingMockTokenProvider {
    async fn bearer_token(&self) -> Result<Zeroizing<String>, ConnectorError> {
        let guard = self.tokens.lock().expect("token lock");
        Ok(Zeroizing::new(
            guard
                .last()
                .cloned()
                .unwrap_or_else(|| "expired".to_string()),
        ))
    }

    async fn invalidate_and_refresh(&self) -> Result<Zeroizing<String>, ConnectorError> {
        let mut guard = self.tokens.lock().expect("token lock");
        if guard.len() > 1 {
            guard.pop();
        }
        Ok(Zeroizing::new(
            guard
                .last()
                .cloned()
                .unwrap_or_else(|| "refreshed".to_string()),
        ))
    }
}

async fn send_raw_http_get(addr: &str, target: &str) -> String {
    let mut stream = TcpStream::connect(addr)
        .await
        .expect("connect loopback callback");
    let req = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .await
        .expect("write callback request");
    let mut resp = Vec::new();
    let _ = stream.read_to_end(&mut resp).await;
    String::from_utf8_lossy(&resp).to_string()
}

fn open_test_store() -> (TempDir, PimStore) {
    let dir = TempDir::new().expect("tempdir");
    let store = PimStore::open(
        StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
        Arc::new(MemoryCredentialVault::new()),
    )
    .expect("open store");
    (dir, store)
}

fn microsoft_account(email: &str, display_name: &str, send_as: Option<&str>) -> Account {
    Account {
        id: AccountId::new_v7(),
        provider: ProviderKind::MicrosoftGraph,
        primary_email: email.to_string(),
        display_name: display_name.to_string(),
        accent_color_hex: 0x0078D4,
        mail_sync_cursor: SyncCursor::None,
        mail_capabilities: ProviderCapabilities::microsoft_graph_default(),
        cal_capabilities: CalendarCapabilities::microsoft_graph_default(),
        settings: AccountSettings {
            send_as_name: send_as.map(str::to_string),
            ..AccountSettings::default()
        },
        created_at: Utc::now(),
    }
}

async fn wait_for_idle(dirty_rx: &async_channel::Receiver<DirtyEvent>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for SyncState::Idle"
        );
        let event = tokio::time::timeout(remaining, dirty_rx.recv())
            .await
            .expect("dirty recv timeout")
            .expect("dirty channel open");
        if matches!(
            event,
            DirtyEvent::SyncStatusChanged {
                state: SyncState::Idle,
                ..
            }
        ) {
            return;
        }
    }
}

#[tokio::test]
async fn oauth_dual_stack_localhost_pkce_state_first_and_refresh_rotation() {
    let server = MockServer::start().await;

    let captured_exchange_body = Arc::new(Mutex::new(String::new()));
    let captured_exchange_clone = Arc::clone(&captured_exchange_body);
    let captured_refresh_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured_refresh_clone = Arc::clone(&captured_refresh_bodies);

    struct TokenResponder {
        exchange_body: Arc<Mutex<String>>,
        refresh_bodies: Arc<Mutex<Vec<String>>>,
    }
    impl Respond for TokenResponder {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let body = String::from_utf8_lossy(&request.body).to_string();
            let params: HashMap<String, String> = form_urlencoded::parse(body.as_bytes())
                .into_owned()
                .collect();
            match params.get("grant_type").map(String::as_str) {
                Some("authorization_code") => {
                    *self.exchange_body.lock().expect("lock") = body;
                    ResponseTemplate::new(200).set_body_json(json!({
                        "token_type": "Bearer",
                        "scope": "openid profile email offline_access User.Read Mail.ReadWrite Mail.Send Calendars.ReadWrite",
                        "expires_in": 3600,
                        "access_token": "ms-access-v1",
                        "refresh_token": "ms-refresh-v1"
                    }))
                }
                Some("refresh_token") => {
                    let mut refreshes = self.refresh_bodies.lock().expect("lock");
                    refreshes.push(body);
                    let next_ver = refreshes.len() + 1;
                    ResponseTemplate::new(200).set_body_json(json!({
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "access_token": format!("ms-access-v{next_ver}"),
                        "refresh_token": format!("ms-refresh-v{next_ver}")
                    }))
                }
                _ => ResponseTemplate::new(400),
            }
        }
    }

    Mock::given(method("POST"))
        .and(path("/common/oauth2/v2.0/token"))
        .respond_with(TokenResponder {
            exchange_body: captured_exchange_clone,
            refresh_bodies: captured_refresh_clone,
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me"))
        .and(header("authorization", "Bearer ms-access-v1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "displayName": "Alex Park",
            "mail": null,
            "userPrincipalName": "alex@contoso.example"
        })))
        .mount(&server)
        .await;

    let mut cfg = MicrosoftOAuthClientConfig::new("ms-public-client-id", None);
    cfg.auth_endpoint = format!("{}/common/oauth2/v2.0/authorize", server.uri());
    cfg.token_endpoint = format!("{}/common/oauth2/v2.0/token", server.uri());
    cfg.graph_base_url = format!("{}/v1.0", server.uri());

    let (auth_url, flow) = start_microsoft_loopback_flow(
        cfg.clone(),
        Some("alex@contoso.example"),
        MicrosoftOAuthScopes::MailAndCalendar,
    )
    .await
    .expect("start loopback flow");

    let port = flow.port();
    assert_eq!(flow.redirect_uri(), format!("http://localhost:{port}"));

    let parsed_auth = Url::parse(&auth_url).expect("parse auth url");
    let auth_params: HashMap<String, String> = parsed_auth.query_pairs().into_owned().collect();
    assert_eq!(
        auth_params.get("redirect_uri").map(String::as_str),
        Some(flow.redirect_uri())
    );
    assert_eq!(
        auth_params.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    assert_eq!(
        auth_params.get("login_hint").map(String::as_str),
        Some("alex@contoso.example")
    );
    let expected_challenge = auth_params
        .get("code_challenge")
        .cloned()
        .expect("code_challenge");
    let expected_state = auth_params.get("state").cloned().expect("state");

    let has_ipv6 = flow.has_ipv6_listener();
    let cancel = CancellationToken::new();
    let exchange_task =
        tokio::spawn(async move { flow.wait_and_exchange(cancel, Duration::from_secs(5)).await });

    // State must be validated before checking ?error=... so forged callbacks cannot abort sign-in.
    let bad_state_resp = send_raw_http_get(
        &format!("127.0.0.1:{port}"),
        "/?error=access_denied&state=wrong-state",
    )
    .await;
    assert!(bad_state_resp.starts_with("HTTP/1.1 400"));

    // Deliver the real callback over IPv6 ::1 when available (matching macOS Safari/Chrome behavior).
    let callback_addr = if has_ipv6 {
        format!("[::1]:{port}")
    } else {
        format!("127.0.0.1:{port}")
    };
    let ok_resp = send_raw_http_get(
        &callback_addr,
        &format!("/?code=ms-auth-code-123&state={expected_state}"),
    )
    .await;
    assert!(ok_resp.starts_with("HTTP/1.1 200"));

    let tokens = exchange_task
        .await
        .expect("join")
        .expect("exchange succeeds");
    assert_eq!(tokens.access_token.as_str(), "ms-access-v1");
    assert_eq!(tokens.refresh_token.as_str(), "ms-refresh-v1");

    let exchange_params: HashMap<String, String> =
        form_urlencoded::parse(captured_exchange_body.lock().expect("lock").as_bytes())
            .into_owned()
            .collect();
    assert!(!exchange_params.contains_key("client_secret"));
    assert_eq!(
        pkce_s256_challenge(exchange_params.get("code_verifier").expect("code_verifier")),
        expected_challenge
    );

    let userinfo = fetch_microsoft_userinfo_from(&cfg.graph_base_url, &tokens.access_token)
        .await
        .expect("fetch /me");
    assert_eq!(userinfo.email, "alex@contoso.example");
    assert_eq!(userinfo.display_name.as_deref(), Some("Alex Park"));

    // Verify rotated refresh_token is stored and used on subsequent refreshes.
    let persisted_rotations = Arc::new(Mutex::new(Vec::<String>::new()));
    let rotations_clone = Arc::clone(&persisted_rotations);
    let source =
        MicrosoftOAuthTokenSource::new(cfg.clone(), tokens.refresh_token.as_str(), None, None)
            .expect("token source")
            .with_refresh_callback(Arc::new(move |updated| {
                rotations_clone
                    .lock()
                    .expect("lock")
                    .push(updated.refresh_token.to_string());
            }));

    let first_refreshed = source.bearer_token().await.expect("first refresh");
    assert_eq!(first_refreshed.as_str(), "ms-access-v2");
    assert_eq!(
        source.current_refresh_token().await.as_str(),
        "ms-refresh-v2"
    );

    let second_refreshed = source
        .invalidate_and_refresh()
        .await
        .expect("second refresh");
    assert_eq!(second_refreshed.as_str(), "ms-access-v3");
    assert_eq!(
        source.current_refresh_token().await.as_str(),
        "ms-refresh-v3"
    );
    assert_eq!(
        persisted_rotations.lock().expect("lock").as_slice(),
        &["ms-refresh-v2".to_string(), "ms-refresh-v3".to_string()]
    );

    {
        let refresh_bodies = captured_refresh_bodies.lock().expect("lock");
        let second_params: HashMap<String, String> =
            form_urlencoded::parse(refresh_bodies[1].as_bytes())
                .into_owned()
                .collect();
        assert_eq!(
            second_params.get("refresh_token").map(String::as_str),
            Some("ms-refresh-v2")
        );
    }

    // Also verify IPv4 127.0.0.1 callback works directly on a second flow.
    let (auth_url_v4, flow_v4) =
        start_microsoft_loopback_flow(cfg, None, MicrosoftOAuthScopes::MailOnly)
            .await
            .expect("start v4 flow");
    let port_v4 = flow_v4.port();
    let state_v4 = Url::parse(&auth_url_v4)
        .expect("parse")
        .query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.to_string())
        .expect("state");
    let cancel_v4 = CancellationToken::new();
    let task_v4 = tokio::spawn(async move {
        flow_v4
            .wait_and_exchange(cancel_v4, Duration::from_secs(5))
            .await
    });
    let resp_v4 = send_raw_http_get(
        &format!("127.0.0.1:{port_v4}"),
        &format!("/?code=v4-code&state={state_v4}"),
    )
    .await;
    assert!(resp_v4.starts_with("HTTP/1.1 200"));
    assert!(task_v4.await.expect("join").is_ok());
}

#[tokio::test]
async fn oauth_rejects_missing_granted_mail_or_calendar_scopes() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "token_type": "Bearer",
            "scope": "openid profile email offline_access User.Read Mail.ReadWrite",
            "expires_in": 3600,
            "access_token": "partial-access",
            "refresh_token": "partial-refresh"
        })))
        .mount(&server)
        .await;

    let mut cfg = MicrosoftOAuthClientConfig::new("ms-client", None);
    cfg.auth_endpoint = format!("{}/authorize", server.uri());
    cfg.token_endpoint = format!("{}/token", server.uri());

    let (auth_url, flow) =
        start_microsoft_loopback_flow(cfg, None, MicrosoftOAuthScopes::MailAndCalendar)
            .await
            .expect("start flow");
    let port = flow.port();
    let state = Url::parse(&auth_url)
        .expect("parse")
        .query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.to_string())
        .expect("state");
    let cancel = CancellationToken::new();
    let task =
        tokio::spawn(async move { flow.wait_and_exchange(cancel, Duration::from_secs(5)).await });

    let _ = send_raw_http_get(
        &format!("127.0.0.1:{port}"),
        &format!("/?code=partial&state={state}"),
    )
    .await;

    let err = task
        .await
        .expect("join")
        .expect_err("missing Calendars.ReadWrite must fail");
    assert!(err.is_auth_revoked(), "expected AuthRevoked, got {err:?}");
}

#[tokio::test]
async fn mail_coordinator_delta_sync_flags_removed_410_recovery_and_search() {
    let server = MockServer::start().await;
    let base = format!("{}/v1.0", server.uri());
    let (_dir, store) = open_test_store();
    let account = microsoft_account("alex@contoso.example", "Work", Some("Alex Park"));
    store.upsert_account(&account).expect("upsert account");

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {"id": "fld-inbox", "displayName": "받은 편지함", "wellKnownName": "inbox", "childFolderCount": 0, "totalItemCount": 2},
                {"id": "fld-archive", "displayName": "Archive", "wellKnownName": "archive", "childFolderCount": 0, "totalItemCount": 0},
                {"id": "fld-sent", "displayName": "Sent Items", "wellKnownName": "sentitems", "childFolderCount": 0, "totalItemCount": 0},
                {"id": "fld-drafts", "displayName": "Drafts", "wellKnownName": "drafts", "childFolderCount": 0, "totalItemCount": 0},
                {"id": "fld-trash", "displayName": "Deleted Items", "wellKnownName": "deleteditems", "childFolderCount": 0, "totalItemCount": 0},
                {"id": "fld-junk", "displayName": "Junk Email", "wellKnownName": "junkemail", "childFolderCount": 0, "totalItemCount": 0},
                {"id": "fld-projects", "displayName": "Projects", "childFolderCount": 1, "totalItemCount": 0}
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders/fld-projects/childFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {"id": "fld-alpha", "displayName": "Alpha", "childFolderCount": 0, "totalItemCount": 0}
            ]
        })))
        .mount(&server)
        .await;

    for empty_folder in [
        "fld-archive",
        "fld-sent",
        "fld-drafts",
        "fld-trash",
        "fld-junk",
        "fld-projects",
        "fld-alpha",
    ] {
        let delta_link =
            format!("{base}/me/mailFolders/{empty_folder}/messages/delta?deltatoken=empty");
        Mock::given(method("GET"))
            .and(path(format!(
                "/v1.0/me/mailFolders/{empty_folder}/messages/delta"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "value": [],
                "@odata.deltaLink": delta_link
            })))
            .mount(&server)
            .await;
    }

    let delta_calls = Arc::new(Mutex::new(0usize));
    let delta_calls_clone = Arc::clone(&delta_calls);
    let base_for_delta = base.clone();
    struct InboxDeltaResponder {
        calls: Arc<Mutex<usize>>,
        base: String,
    }
    impl Respond for InboxDeltaResponder {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let query: HashMap<String, String> = request.url.query_pairs().into_owned().collect();
            if query.get("skiptoken").map(String::as_str) == Some("page2") {
                return ResponseTemplate::new(200).set_body_json(json!({
                    "value": [{
                        "id": "msg-2",
                        "conversationId": "conv-2",
                        "parentFolderId": "fld-inbox",
                        "isRead": false,
                        "isDraft": false,
                        "flag": {"flagStatus": "notFlagged"},
                        "receivedDateTime": "2026-12-24T10:05:00Z"
                    }],
                    "@odata.deltaLink": format!("{}/me/mailFolders/fld-inbox/messages/delta?deltatoken=tok1", self.base)
                }));
            }
            if query.get("deltatoken").map(String::as_str) == Some("tok1") {
                return ResponseTemplate::new(200).set_body_json(json!({
                    "value": [
                        {
                            "id": "msg-1",
                            "conversationId": "conv-1",
                            "parentFolderId": "fld-inbox",
                            "isRead": true,
                            "isDraft": false,
                            "flag": {"flagStatus": "flagged"}
                        },
                        {
                            "id": "msg-2",
                            "@removed": {"reason": "deleted"}
                        }
                    ],
                    "@odata.deltaLink": format!("{}/me/mailFolders/fld-inbox/messages/delta?deltatoken=tok2", self.base)
                }));
            }
            if query.get("deltatoken").map(String::as_str) == Some("tok2") {
                return ResponseTemplate::new(410).set_body_json(json!({
                    "error": {"code": "syncStateNotFound", "message": "Delta token expired"}
                }));
            }

            let mut count = self.calls.lock().expect("lock");
            *count += 1;
            if *count == 1 {
                ResponseTemplate::new(200).set_body_json(json!({
                    "value": [{
                        "id": "msg-1",
                        "conversationId": "conv-1",
                        "parentFolderId": "fld-inbox",
                        "isRead": false,
                        "isDraft": false,
                        "flag": {"flagStatus": "notFlagged"},
                        "receivedDateTime": "2026-12-24T10:00:00Z"
                    }],
                    "@odata.nextLink": format!("{}/me/mailFolders/fld-inbox/messages/delta?skiptoken=page2", self.base)
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "value": [{
                        "id": "msg-1",
                        "conversationId": "conv-1",
                        "parentFolderId": "fld-inbox",
                        "isRead": true,
                        "isDraft": false,
                        "flag": {"flagStatus": "flagged"},
                        "receivedDateTime": "2026-12-24T10:00:00Z"
                    }],
                    "@odata.deltaLink": format!("{}/me/mailFolders/fld-inbox/messages/delta?deltatoken=tok3", self.base)
                }))
            }
        }
    }

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders/fld-inbox/messages/delta"))
        .respond_with(InboxDeltaResponder {
            calls: delta_calls_clone,
            base: base_for_delta,
        })
        .mount(&server)
        .await;

    let mime1_fetches = Arc::new(Mutex::new(0usize));
    let mime1_fetches_clone = Arc::clone(&mime1_fetches);
    struct CountingFullMessageResponder {
        count: Arc<Mutex<usize>>,
        body: serde_json::Value,
    }
    impl Respond for CountingFullMessageResponder {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            *self.count.lock().expect("lock") += 1;
            ResponseTemplate::new(200).set_body_json(self.body.clone())
        }
    }

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/msg-1"))
        .respond_with(CountingFullMessageResponder {
            count: mime1_fetches_clone,
            body: json!({
                "id": "msg-1",
                "conversationId": "conv-1",
                "parentFolderId": "fld-inbox",
                "internetMessageId": "<msg-1@fabrikam.example>",
                "subject": "프로젝트 보고서",
                "from": {"emailAddress": {"name": "Sender One", "address": "sender1@fabrikam.example"}},
                "toRecipients": [{"emailAddress": {"name": "Alex Park", "address": "alex@contoso.example"}}],
                "isRead": false,
                "isDraft": false,
                "flag": {"flagStatus": "flagged"},
                "receivedDateTime": "2026-12-24T10:00:00Z",
                "bodyPreview": "프로젝트 보고서 확인 부탁드립니다.",
                "body": {"contentType": "text", "content": "프로젝트 보고서 확인 부탁드립니다."},
                "attachments": []
            }),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/msg-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg-2",
            "conversationId": "conv-2",
            "parentFolderId": "fld-inbox",
            "internetMessageId": "<msg-2@fabrikam.example>",
            "subject": "Second Message",
            "from": {"emailAddress": {"name": "Sender Two", "address": "sender2@fabrikam.example"}},
            "toRecipients": [{"emailAddress": {"name": "Alex Park", "address": "alex@contoso.example"}}],
            "isRead": true,
            "isDraft": false,
            "flag": {"flagStatus": "notFlagged"},
            "receivedDateTime": "2026-12-24T10:05:00Z",
            "bodyPreview": "Will be removed on delta.",
            "body": {"contentType": "text", "content": "Will be removed on delta."},
            "attachments": []
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages"))
        .and(header("consistencylevel", "eventual"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [{
                "id": "msg-old-search",
                "conversationId": "conv-old",
                "parentFolderId": "fld-archive",
                "isRead": true,
                "isDraft": false,
                "flag": {"flagStatus": "notFlagged"},
                "receivedDateTime": "2026-11-01T08:00:00Z"
            }]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/msg-old-search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg-old-search",
            "conversationId": "conv-old",
            "parentFolderId": "fld-archive",
            "internetMessageId": "<msg-old@fabrikam.example>",
            "subject": "Quarterly Budget",
            "from": {"emailAddress": {"name": "Archive Bot", "address": "bot@fabrikam.example"}},
            "toRecipients": [{"emailAddress": {"name": "Alex Park", "address": "alex@contoso.example"}}],
            "isRead": true,
            "isDraft": false,
            "flag": {"flagStatus": "notFlagged"},
            "receivedDateTime": "2026-11-01T08:00:00Z",
            "bodyPreview": "Budget numbers attached.",
            "body": {"contentType": "text", "content": "Budget numbers attached."},
            "attachments": []
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders/fld-trash/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {"id": "msg-bulk-1"},
                {"id": "msg-bulk-2"},
                {"id": "msg-bulk-3"}
            ]
        })))
        .mount(&server)
        .await;

    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(
            &account.primary_email,
            Arc::new(StaticTokenProvider("ms-token".to_string())),
        )
        .with_base_url(&base),
    )
    .expect("mail driver");

    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let (handle, join) = AccountCoordinator::spawn(
        account.id,
        Box::new(driver),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        CoordinatorConfig::default(),
    );

    // 1. Initial sync: discovers well-known + nested folders and paginates 2 pages of Inbox.
    handle.sync_now().await.expect("sync 1");
    wait_for_idle(&dirty_rx).await;

    let cols = store.list_collections(account.id).expect("collections");
    assert!(
        cols.iter()
            .any(|c| c.remote_id == "fld-inbox" && c.system_role == Some(SystemRole::Inbox))
    );
    assert!(
        cols.iter()
            .any(|c| c.remote_id == "fld-alpha" && c.path.parents == vec!["Projects".to_string()])
    );

    let inbox_threads = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 50,
            cursor: None,
        })
        .expect("list threads")
        .items;
    assert_eq!(inbox_threads.len(), 2);
    assert_eq!(*mime1_fetches.lock().expect("lock"), 1);

    // Hangul FTS5 search works on raw MIME ingested from Graph $value.
    let hangul_hits = store
        .search_threads(&parse_search_query("프로젝트"), 20)
        .expect("hangul search");
    assert_eq!(hangul_hits.len(), 1);

    // 2. Incremental delta sync: updates flags on msg-1 (without re-fetching $value) and removes msg-2.
    handle.sync_now().await.expect("sync 2");
    wait_for_idle(&dirty_rx).await;

    let inbox_after_delta = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 50,
            cursor: None,
        })
        .expect("list after delta")
        .items;
    assert_eq!(inbox_after_delta.len(), 1);
    assert_eq!(inbox_after_delta[0].unread_count, 0);
    assert!(inbox_after_delta[0].is_starred);
    assert_eq!(
        *mime1_fetches.lock().expect("lock"),
        1,
        "flag-only delta update must not re-download raw MIME"
    );

    // 3. 410 syncStateNotFound recovery resets deltaLink and persists tok3.
    handle.sync_now().await.expect("sync 3 (410 recovery)");
    wait_for_idle(&dirty_rx).await;
    let saved_account = store
        .get_account(account.id)
        .expect("get account")
        .expect("exists");
    match saved_account.mail_sync_cursor {
        SyncCursor::MicrosoftGraph { folder_delta_links } => {
            assert!(
                folder_delta_links
                    .get("fld-inbox")
                    .is_some_and(|link| link.contains("deltatoken=tok3")),
                "expected recovered deltatoken=tok3, got {folder_delta_links:?}"
            );
        }
        other => panic!("expected MicrosoftGraph cursor, got {other:?}"),
    }

    // 4. Remote $search hydrates older server-only message.
    let search_hits = handle
        .search_remote_threads(
            RemoteSearchQuery {
                text: vec!["Budget".to_string()],
                ..RemoteSearchQuery::default()
            },
            10,
        )
        .await
        .expect("remote search");
    assert_eq!(search_hits.len(), 1);

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn mail_coordinator_outbox_mutations_mime_sendmail_401_and_429_recovery() {
    let server = MockServer::start().await;
    let base = format!("{}/v1.0", server.uri());
    let (_dir, store) = open_test_store();
    let account = microsoft_account("alex@contoso.example", "Work", Some("Alex Park"));
    store.upsert_account(&account).expect("upsert account");

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {"id": "fld-inbox", "displayName": "Inbox", "wellKnownName": "inbox", "childFolderCount": 0},
                {"id": "fld-archive", "displayName": "Archive", "wellKnownName": "archive", "childFolderCount": 0},
                {"id": "fld-sent", "displayName": "Sent Items", "wellKnownName": "sentitems", "childFolderCount": 0},
                {"id": "fld-drafts", "displayName": "Drafts", "wellKnownName": "drafts", "childFolderCount": 0},
                {"id": "fld-trash", "displayName": "Deleted Items", "wellKnownName": "deleteditems", "childFolderCount": 0},
                {"id": "fld-junk", "displayName": "Junk Email", "wellKnownName": "junkemail", "childFolderCount": 0}
            ]
        })))
        .mount(&server)
        .await;

    for folder in [
        "fld-archive",
        "fld-sent",
        "fld-drafts",
        "fld-trash",
        "fld-junk",
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/v1.0/me/mailFolders/{folder}/messages/delta")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "value": [],
                "@odata.deltaLink": format!("{base}/me/mailFolders/{folder}/messages/delta?deltatoken=d0")
            })))
            .mount(&server)
            .await;
    }

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders/fld-inbox/messages/delta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [{
                "id": "msg-mut",
                "conversationId": "conv-mut",
                "parentFolderId": "fld-inbox",
                "isRead": false,
                "isDraft": false,
                "flag": {"flagStatus": "notFlagged"},
                "receivedDateTime": "2026-12-24T11:00:00Z"
            }],
            "@odata.deltaLink": format!("{base}/me/mailFolders/fld-inbox/messages/delta?deltatoken=d1")
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/messages/msg-mut"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg-mut",
            "conversationId": "conv-mut",
            "parentFolderId": "fld-inbox",
            "internetMessageId": "<msg-mut@fabrikam.example>",
            "subject": "Action Item",
            "from": {"emailAddress": {"name": "Partner", "address": "partner@fabrikam.example"}},
            "toRecipients": [{"emailAddress": {"name": "Alex Park", "address": "alex@contoso.example"}}],
            "isRead": false,
            "isDraft": false,
            "flag": {"flagStatus": "notFlagged"},
            "receivedDateTime": "2026-12-24T11:00:00Z",
            "bodyPreview": "Please triage.",
            "body": {"contentType": "text", "content": "Please triage."},
            "attachments": []
        })))
        .mount(&server)
        .await;

    let move_destinations = Arc::new(Mutex::new(Vec::<String>::new()));
    let move_dest_clone = Arc::clone(&move_destinations);
    let move_attempts = Arc::new(Mutex::new(0usize));
    let move_attempts_clone = Arc::clone(&move_attempts);
    struct MoveResponder {
        destinations: Arc<Mutex<Vec<String>>>,
        attempts: Arc<Mutex<usize>>,
    }
    impl Respond for MoveResponder {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let mut attempts = self.attempts.lock().expect("lock");
            *attempts += 1;
            // First call tests 401 -> single-flight refresh retry.
            if *attempts == 1 {
                return ResponseTemplate::new(401);
            }
            // Second call tests 429 Retry-After: 0 inline retry.
            if *attempts == 2 {
                return ResponseTemplate::new(429).insert_header("Retry-After", "0");
            }
            let json: serde_json::Value = serde_json::from_slice(&request.body).expect("move json");
            let dest = json["destinationId"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            self.destinations.lock().expect("lock").push(dest);
            ResponseTemplate::new(201).set_body_json(json!({"id": "msg-mut"}))
        }
    }

    Mock::given(method("POST"))
        .and(path("/v1.0/me/messages/msg-mut/move"))
        .respond_with(MoveResponder {
            destinations: move_dest_clone,
            attempts: move_attempts_clone,
        })
        .mount(&server)
        .await;

    let patch_bodies = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let patch_bodies_clone = Arc::clone(&patch_bodies);
    struct PatchRecorder(Arc<Mutex<Vec<serde_json::Value>>>);
    impl Respond for PatchRecorder {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let json: serde_json::Value =
                serde_json::from_slice(&request.body).expect("patch json");
            self.0.lock().expect("lock").push(json);
            ResponseTemplate::new(200).set_body_json(json!({"id": "msg-mut"}))
        }
    }
    Mock::given(method("PATCH"))
        .and(path("/v1.0/me/messages/msg-mut"))
        .respond_with(PatchRecorder(patch_bodies_clone))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1.0/me/messages"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": "draft-remote-1",
            "conversationId": "conv-draft-1"
        })))
        .mount(&server)
        .await;

    let captured_sent_mime = Arc::new(Mutex::new(Vec::<u8>::new()));
    let captured_sent_clone = Arc::clone(&captured_sent_mime);
    struct SendMailRecorder(Arc<Mutex<Vec<u8>>>);
    impl Respond for SendMailRecorder {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let ct = request
                .headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            assert!(
                ct.starts_with("text/plain"),
                "Graph MIME sendMail requires text/plain, got {ct}"
            );
            let decoded = BASE64_STANDARD
                .decode(&request.body)
                .expect("base64-encoded RFC 5322 MIME");
            *self.0.lock().expect("lock") = decoded;
            ResponseTemplate::new(202)
        }
    }
    Mock::given(method("POST"))
        .and(path("/v1.0/me/sendMail"))
        .respond_with(SendMailRecorder(captured_sent_clone))
        .mount(&server)
        .await;

    let token_provider = Arc::new(RotatingMockTokenProvider::new(vec![
        "expired-tok",
        "fresh-tok",
    ]));
    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders/fld-trash/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {"id": "msg-bulk-1"},
                {"id": "msg-bulk-2"},
                {"id": "msg-bulk-3"}
            ]
        })))
        .mount(&server)
        .await;

    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(&account.primary_email, token_provider)
            .with_base_url(&base)
            .with_max_inline_retry_wait(Duration::from_secs(1)),
    )
    .expect("mail driver");

    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let (handle, join) = AccountCoordinator::spawn(
        account.id,
        Box::new(driver),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        CoordinatorConfig::default(),
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_idle(&dirty_rx).await;

    let thread_id = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 50,
            cursor: None,
        })
        .expect("threads")
        .items[0]
        .id;

    // Done (archive), Read, Star, Trash, Draft, and MIME Send with send_as_name + HTML signature.
    store
        .mark_done_archive(account.id, thread_id)
        .expect("done");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain done");

    store
        .set_unread(account.id, thread_id, false)
        .expect("read");
    store
        .set_starred(account.id, thread_id, true)
        .expect("star");
    store.move_to_trash(account.id, thread_id).expect("trash");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain triage");

    let compiled_send = compile_markdown_to_mime(&MarkdownComposeRequest {
        mode: ComposeMode::New,
        message_id: None,
        from: account.outbound_email_address(),
        to: vec![EmailAddress::new(Some("Peer"), "peer@fabrikam.example")],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "Quarterly Update".to_string(),
        date: Some(Utc::now()),
        in_reply_to: None,
        references: Vec::new(),
        markdown_body: "Hello **team**.".to_string(),
        html_body: None,
        signature_html: Some("<strong>Alex Park</strong><br>Engineering".to_string()),
        quoted_context: None,
        inline_resources: Vec::new(),
        attachments: Vec::new(),
    })
    .expect("compile mime");
    let raw_blob = store
        .blobs()
        .write_raw_eml(account.id, &compiled_send.raw_rfc5322)
        .expect("write eml");

    store
        .save_draft(DraftSaveRequest {
            account_id: account.id,
            draft_message_id: None,
            thread_id: None,
            remote_draft_id: None,
            from: account.outbound_email_address(),
            to: vec![EmailAddress::new(Some("Peer"), "peer@fabrikam.example")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Draft Subject".to_string(),
            snippet: "Draft".to_string(),
            raw_eml_relpath: raw_blob.relpath.clone(),
            now: Utc::now(),
        })
        .expect("save draft");

    store
        .enqueue_send_with_hold(SendHoldRequest {
            account_id: account.id,
            thread_id: None,
            from: account.outbound_email_address(),
            to: vec![EmailAddress::new(Some("Peer"), "peer@fabrikam.example")],
            subject: "Quarterly Update".to_string(),
            snippet: "Hello team.".to_string(),
            rfc_message_id: compiled_send.rfc_message_id,
            raw_eml_relpath: raw_blob.relpath,
            associated_remote_draft_id: None,
            hold_duration_secs: 0,
            now: Utc::now(),
        })
        .expect("enqueue send");

    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain draft and send");

    assert_eq!(
        move_destinations.lock().expect("lock").as_slice(),
        &["fld-archive".to_string(), "fld-trash".to_string()]
    );
    {
        let patches = patch_bodies.lock().expect("lock");
        assert!(patches.iter().any(|p| p == &json!({"isRead": true})));
        assert!(
            patches
                .iter()
                .any(|p| p == &json!({"flag": {"flagStatus": "flagged"}}))
        );
    }

    let sent_bytes = captured_sent_mime.lock().expect("lock").clone();
    let parsed_sent = pigeon_core::mime::parse_mime_message(&sent_bytes).expect("parse sent MIME");
    assert_eq!(parsed_sent.from.len(), 1);
    assert_eq!(parsed_sent.from[0].name.as_deref(), Some("Alex Park"));
    assert_eq!(parsed_sent.from[0].email, "alex@contoso.example");
    assert!(
        parsed_sent.text_html.as_deref().is_some_and(|html| html
            .contains("<strong>Alex Park</strong>")
            && html.contains("Engineering")),
        "expected HTML signature in multipart/alternative HTML part, got {:?}",
        parsed_sent.text_html
    );
    assert!(
        store
            .list_pending_mail_outbox(account.id)
            .expect("pending")
            .is_empty()
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn calendar_coordinator_discovery_readonly_guard_delta_crud_and_native_rsvp() {
    let server = MockServer::start().await;
    let base = format!("{}/v1.0", server.uri());
    let (_dir, store) = open_test_store();
    let account = microsoft_account("alex@contoso.example", "Work", Some("Alex Park"));
    store.upsert_account(&account).expect("upsert account");

    Mock::given(method("GET"))
        .and(path("/v1.0/me/calendars"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {
                    "id": "cal-primary",
                    "name": "Calendar",
                    "hexColor": "#0078D4",
                    "canEdit": true,
                    "isDefaultCalendar": true
                },
                {
                    "id": "cal-holidays",
                    "name": "Company Holidays",
                    "hexColor": "#107C10",
                    "canEdit": false,
                    "isDefaultCalendar": false
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/calendars/cal-holidays/events/delta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [],
            "@odata.deltaLink": format!("{base}/me/calendars/cal-holidays/events/delta?deltatoken=h1")
        })))
        .mount(&server)
        .await;

    let base_for_cal = base.clone();
    struct CalendarDeltaResponder(String);
    impl Respond for CalendarDeltaResponder {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let query: HashMap<String, String> = request.url.query_pairs().into_owned().collect();
            if query.get("deltatoken").map(String::as_str) == Some("c1") {
                return ResponseTemplate::new(200).set_body_json(json!({
                    "value": [
                        {
                            "id": "ev-to-remove",
                            "@removed": {"reason": "deleted"}
                        }
                    ],
                    "@odata.deltaLink": format!("{}/me/calendars/cal-primary/events/delta?deltatoken=c2", self.0)
                }));
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "value": [
                    {
                        "id": "ev-teams",
                        "iCalUId": "uid-teams-1",
                        "changeKey": "etag-1",
                        "subject": "Architecture Review",
                        "body": {"contentType": "html", "content": "<p>Review Graph v1.0</p>"},
                        "start": {"dateTime": "2026-12-26T10:00:00.0000000", "timeZone": "UTC"},
                        "end": {"dateTime": "2026-12-26T11:00:00.0000000", "timeZone": "UTC"},
                        "isAllDay": false,
                        "originalStartTimeZone": "Korea Standard Time",
                        "location": {"displayName": "Room 4A"},
                        "onlineMeeting": {"joinUrl": "https://teams.microsoft.com/l/meetup-join/review"},
                        "organizer": {"emailAddress": {"name": "Organizer", "address": "organizer@contoso.example"}},
                        "attendees": [
                            {"emailAddress": {"name": "Alex Park", "address": "alex@contoso.example"}, "status": {"response": "notResponded"}}
                        ],
                        "responseStatus": {"response": "notResponded"},
                        "type": "singleInstance",
                        "showAs": "busy",
                        "isCancelled": false,
                        "isReminderOn": true,
                        "reminderMinutesBeforeStart": 15
                    },
                    {
                        "id": "ev-allday",
                        "iCalUId": "uid-allday-1",
                        "subject": "Offsite Day",
                        "start": {"dateTime": "2026-12-27T00:00:00.0000000", "timeZone": "UTC"},
                        "end": {"dateTime": "2026-12-28T00:00:00.0000000", "timeZone": "UTC"},
                        "isAllDay": true,
                        "type": "singleInstance"
                    },
                    {
                        "id": "ev-recurring",
                        "iCalUId": "uid-recurring-1",
                        "subject": "Weekly Sync",
                        "start": {"dateTime": "2026-12-28T09:00:00.0000000", "timeZone": "UTC"},
                        "end": {"dateTime": "2026-12-28T09:30:00.0000000", "timeZone": "UTC"},
                        "isAllDay": false,
                        "type": "seriesMaster",
                        "recurrence": {
                            "pattern": {"type": "weekly", "interval": 1, "daysOfWeek": ["monday", "wednesday"]},
                            "range": {"type": "numbered", "startDate": "2026-12-28", "numberOfOccurrences": 4}
                        }
                    },
                    {
                        "id": "ev-to-remove",
                        "iCalUId": "uid-remove-1",
                        "subject": "Ephemeral Sync",
                        "start": {"dateTime": "2026-12-29T14:00:00.0000000", "timeZone": "UTC"},
                        "end": {"dateTime": "2026-12-29T14:30:00.0000000", "timeZone": "UTC"},
                        "isAllDay": false,
                        "type": "singleInstance"
                    }
                ],
                "@odata.deltaLink": format!("{}/me/calendars/cal-primary/events/delta?deltatoken=c1", self.0)
            }))
        }
    }

    Mock::given(method("GET"))
        .and(path("/v1.0/me/calendars/cal-primary/events/delta"))
        .respond_with(CalendarDeltaResponder(base_for_cal))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1.0/me/calendars/cal-primary/events"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": "ev-created-remote",
            "changeKey": "ck-created"
        })))
        .mount(&server)
        .await;

    Mock::given(method("PATCH"))
        .and(path("/v1.0/me/events/ev-created-remote"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "ev-created-remote",
            "changeKey": "ck-updated"
        })))
        .mount(&server)
        .await;

    Mock::given(method("DELETE"))
        .and(path("/v1.0/me/events/ev-created-remote"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let rsvp_actions = Arc::new(Mutex::new(Vec::<String>::new()));
    for action in ["accept", "tentativelyAccept", "decline"] {
        let log = Arc::clone(&rsvp_actions);
        let action_name = action.to_string();
        struct RsvpRecorder {
            log: Arc<Mutex<Vec<String>>>,
            action: String,
        }
        impl Respond for RsvpRecorder {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body: serde_json::Value =
                    serde_json::from_slice(&request.body).expect("rsvp json");
                assert_eq!(body["sendResponse"], json!(true));
                self.log.lock().expect("lock").push(self.action.clone());
                ResponseTemplate::new(202)
            }
        }
        Mock::given(method("POST"))
            .and(path(format!("/v1.0/me/events/ev-teams/{action}")))
            .respond_with(RsvpRecorder {
                log,
                action: action_name,
            })
            .mount(&server)
            .await;
    }

    let cal_adapter = Arc::new(PimStoreCalendarAdapter::new(store.clone()));
    let cal_connector = MicrosoftGraphCalendarConnector::new(
        MicrosoftGraphCalendarConfig::new(
            &account.primary_email,
            Arc::new(StaticTokenProvider("ms-cal-token".to_string())),
        )
        .with_base_url(&base),
        account.id,
    )
    .expect("cal connector");

    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let (handle, join) = AccountCoordinator::spawn_connection(
        account.id,
        CoordinatorConnection {
            driver: None,
            calendar: Some(CoordinatorCalendar {
                connector: Box::new(cal_connector),
                store: cal_adapter,
            }),
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        CoordinatorConfig::default(),
    );

    // 1. Initial calendar sync.
    handle.sync_now().await.expect("cal sync 1");
    wait_for_idle(&dirty_rx).await;

    let calendars = store.list_calendars(Some(account.id)).expect("calendars");
    assert_eq!(calendars.len(), 2);
    let primary = calendars
        .iter()
        .find(|c| c.remote_id_or_href == "cal-primary")
        .expect("primary");
    let holidays = calendars
        .iter()
        .find(|c| c.remote_id_or_href == "cal-holidays")
        .expect("holidays");
    assert!(primary.is_writable && primary.is_primary);
    assert_eq!(primary.color_hex, 0x0078D4);
    assert!(!holidays.is_writable);

    // Read-only calendar enforces StoreError::ReadOnlyCalendar.
    let window = OccurrenceWindow {
        start: Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap(),
        end: Utc.with_ymd_and_hms(2027, 2, 1, 0, 0, 0).unwrap(),
        display_tz: pigeon_core::ical::Tz::UTC,
    };
    let ro_err = store
        .change_calendar_series(
            CalendarSeriesKey {
                account_id: account.id,
                calendar_id: holidays.id,
                ical_uid: "forbidden-uid".to_string(),
            },
            window,
            |_| Ok(EventSeries::from_members(Vec::new())),
        )
        .expect_err("read-only calendar must reject edits");
    assert!(matches!(ro_err, StoreError::ReadOnlyCalendar));

    // Verify synced events: Teams URL, timezone normalization, all-day, and recurring occurrences.
    let teams_ev = store
        .get_calendar_event_by_remote(primary.id, "ev-teams")
        .expect("get teams")
        .expect("teams exists");
    assert_eq!(
        teams_ev.conference_url.as_deref(),
        Some("https://teams.microsoft.com/l/meetup-join/review")
    );
    assert_eq!(teams_ev.timezone_iana, "Asia/Seoul");
    assert!(teams_ev.raw_ics_relpath.is_some());

    let recurring_ev = store
        .get_calendar_event_by_remote(primary.id, "ev-recurring")
        .expect("get recurring")
        .expect("recurring exists");
    assert_eq!(
        recurring_ev.rrule.as_deref(),
        Some("FREQ=WEEKLY;BYDAY=MO,WE;COUNT=4")
    );
    let occs = store
        .list_calendar_occurrences(&CalendarRangeQuery {
            window_start: Utc.with_ymd_and_hms(2026, 12, 25, 0, 0, 0).unwrap(),
            window_end: Utc.with_ymd_and_hms(2027, 1, 15, 0, 0, 0).unwrap(),
            visible_only: true,
        })
        .expect("occurrences");
    assert_eq!(
        occs.iter()
            .filter(|o| o.ical_uid == "uid-recurring-1")
            .count(),
        4
    );

    // 2. Delta sync removes @removed event.
    handle.sync_now().await.expect("cal sync 2");
    wait_for_idle(&dirty_rx).await;
    assert!(
        store
            .get_calendar_event_by_remote(primary.id, "ev-to-remove")
            .expect("query removed")
            .is_none()
    );

    // 3. Create, Update, and Delete an event via CalendarOutbox.
    let created_key = CalendarSeriesKey {
        account_id: account.id,
        calendar_id: primary.id,
        ical_uid: "uid-new-local".to_string(),
    };
    let created_id = EventId::new_v7();
    let new_ev = CalendarEvent {
        id: created_id,
        calendar_id: primary.id,
        account_id: account.id,
        remote_id_or_href: format!("local-ev-{created_id}"),
        remote_etag: None,
        ical_uid: created_key.ical_uid.clone(),
        recurrence_id_utc: None,
        sequence: 0,
        summary: "Created on Pigeon".to_string(),
        description: "Body".to_string(),
        location: Some("HQ".to_string()),
        conference_url: None,
        start_utc: Utc.with_ymd_and_hms(2026, 12, 30, 10, 0, 0).unwrap(),
        end_utc: Utc.with_ymd_and_hms(2026, 12, 30, 11, 0, 0).unwrap(),
        timezone_iana: "UTC".to_string(),
        is_all_day: false,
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
    };
    store
        .change_calendar_series(created_key.clone(), window, move |_| {
            Ok(EventSeries::from_members(vec![
                pigeon_core::model::CalendarSeriesMember {
                    event: new_ev,
                    attendees: Vec::new(),
                },
            ]))
        })
        .expect("enqueue create");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain create");

    let synced_created = store
        .get_calendar_event(created_id)
        .expect("get created")
        .expect("exists");
    assert_eq!(synced_created.remote_id_or_href, "ev-created-remote");
    assert_eq!(synced_created.remote_etag.as_deref(), Some("ck-created"));

    store
        .change_calendar_series(created_key.clone(), window, |series| {
            let mut members = series.into_members();
            members[0].event.summary = "Updated Title".to_string();
            Ok(EventSeries::from_members(members))
        })
        .expect("enqueue update");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain update");

    store
        .change_calendar_series(created_key, window, |_| {
            Ok(EventSeries::from_members(Vec::new()))
        })
        .expect("enqueue delete");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain delete");

    // 4. Native RSVP: Accept, Tentative, Decline via /accept, /tentativelyAccept, /decline.
    for response in [
        RsvpStatus::Accepted,
        RsvpStatus::Tentative,
        RsvpStatus::Declined,
    ] {
        store
            .enqueue_calendar_rsvp(CalendarRsvpRequest {
                account_id: account.id,
                calendar_id: primary.id,
                event_id: teams_ev.id,
                ical_uid: teams_ev.ical_uid.clone(),
                sequence: 0,
                scope: RecurrenceScope::EntireSeries,
                response,
                comment: Some("See you there".to_string()),
                source_message_id: None,
            })
            .expect("enqueue rsvp");
        handle
            .flush_all_holds_and_drain()
            .await
            .expect("drain rsvp");
    }

    assert_eq!(
        rsvp_actions.lock().expect("lock").as_slice(),
        &[
            "accept".to_string(),
            "tentativelyAccept".to_string(),
            "decline".to_string()
        ]
    );
    assert!(
        store
            .list_pending_mail_outbox(account.id)
            .expect("no duplicate imip mail")
            .is_empty()
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn mail_coordinator_bulk_outbox_mutations_update_all_three_conversations() {
    use std::collections::BTreeSet;
    use wiremock::matchers::path_regex;

    let server = MockServer::start().await;
    let base = format!("{}/v1.0", server.uri());
    let (_dir, store) = open_test_store();
    let account = microsoft_account("alex@contoso.example", "Work", Some("Alex Park"));
    store.upsert_account(&account).expect("upsert account");

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {"id": "fld-inbox", "displayName": "Inbox", "wellKnownName": "inbox", "childFolderCount": 0},
                {"id": "fld-archive", "displayName": "Archive", "wellKnownName": "archive", "childFolderCount": 0},
                {"id": "fld-sent", "displayName": "Sent Items", "wellKnownName": "sentitems", "childFolderCount": 0},
                {"id": "fld-drafts", "displayName": "Drafts", "wellKnownName": "drafts", "childFolderCount": 0},
                {"id": "fld-trash", "displayName": "Deleted Items", "wellKnownName": "deleteditems", "childFolderCount": 0},
                {"id": "fld-junk", "displayName": "Junk Email", "wellKnownName": "junkemail", "childFolderCount": 0},
                {"id": "fld-projects", "displayName": "Projects", "childFolderCount": 0}
            ]
        })))
        .mount(&server)
        .await;

    for folder in [
        "fld-archive",
        "fld-sent",
        "fld-drafts",
        "fld-trash",
        "fld-junk",
        "fld-projects",
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/v1.0/me/mailFolders/{folder}/messages/delta")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "value": [],
                "@odata.deltaLink": format!("{base}/me/mailFolders/{folder}/messages/delta?deltatoken=d0")
            })))
            .mount(&server)
            .await;
    }

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders/fld-inbox/messages/delta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {
                    "id": "msg-bulk-1",
                    "conversationId": "conv-bulk-1",
                    "parentFolderId": "fld-inbox",
                    "isRead": false,
                    "isDraft": false,
                    "flag": {"flagStatus": "notFlagged"},
                    "receivedDateTime": "2026-12-24T10:00:00Z"
                },
                {
                    "id": "msg-bulk-2",
                    "conversationId": "conv-bulk-2",
                    "parentFolderId": "fld-inbox",
                    "isRead": false,
                    "isDraft": false,
                    "flag": {"flagStatus": "notFlagged"},
                    "receivedDateTime": "2026-12-24T10:01:00Z"
                },
                {
                    "id": "msg-bulk-3",
                    "conversationId": "conv-bulk-3",
                    "parentFolderId": "fld-inbox",
                    "isRead": false,
                    "isDraft": false,
                    "flag": {"flagStatus": "notFlagged"},
                    "receivedDateTime": "2026-12-24T10:02:00Z"
                }
            ],
            "@odata.deltaLink": format!("{base}/me/mailFolders/fld-inbox/messages/delta?deltatoken=d1")
        })))
        .mount(&server)
        .await;

    for (idx, received) in [
        (1, "2026-12-24T10:00:00Z"),
        (2, "2026-12-24T10:01:00Z"),
        (3, "2026-12-24T10:02:00Z"),
    ] {
        let msg_id = format!("msg-bulk-{idx}");
        let conv_id = format!("conv-bulk-{idx}");
        Mock::given(method("GET"))
            .and(path(format!("/v1.0/me/messages/{msg_id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": msg_id,
                "conversationId": conv_id,
                "parentFolderId": "fld-inbox",
                "internetMessageId": format!("<bulk-{idx}@fabrikam.example>"),
                "subject": format!("Bulk thread {idx}"),
                "from": {"emailAddress": {"name": "Partner", "address": "partner@fabrikam.example"}},
                "toRecipients": [{"emailAddress": {"name": "Alex Park", "address": "alex@contoso.example"}}],
                "isRead": false,
                "isDraft": false,
                "flag": {"flagStatus": "notFlagged"},
                "receivedDateTime": received,
                "bodyPreview": format!("Body {idx}"),
                "body": {"contentType": "text", "content": format!("Body {idx}")},
                "attachments": []
            })))
            .mount(&server)
            .await;
    }

    let moves = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let moves_clone = Arc::clone(&moves);
    struct RecordMoveResponder {
        moves: Arc<Mutex<Vec<(String, String)>>>,
    }
    impl Respond for RecordMoveResponder {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let msg_id = request
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .and_then(|rest| rest.strip_suffix("/move"))
                .unwrap_or_default()
                .to_string();
            let body: serde_json::Value = serde_json::from_slice(&request.body).expect("move json");
            let dest = body["destinationId"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            self.moves
                .lock()
                .expect("lock")
                .push((msg_id.clone(), dest));
            ResponseTemplate::new(201).set_body_json(json!({"id": msg_id}))
        }
    }
    Mock::given(method("POST"))
        .and(path_regex(r"^/v1\.0/me/messages/msg-bulk-[123]/move$"))
        .respond_with(RecordMoveResponder { moves: moves_clone })
        .mount(&server)
        .await;

    let deletes = Arc::new(Mutex::new(Vec::<String>::new()));
    let deletes_clone = Arc::clone(&deletes);
    struct RecordDeleteResponder {
        deletes: Arc<Mutex<Vec<String>>>,
    }
    impl Respond for RecordDeleteResponder {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let msg_id = request
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .unwrap_or_default()
                .to_string();
            self.deletes.lock().expect("lock").push(msg_id);
            ResponseTemplate::new(204)
        }
    }
    Mock::given(method("DELETE"))
        .and(path_regex(r"^/v1\.0/me/messages/msg-bulk-[123]$"))
        .respond_with(RecordDeleteResponder {
            deletes: deletes_clone,
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders/fld-trash/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {"id": "msg-bulk-1"},
                {"id": "msg-bulk-2"},
                {"id": "msg-bulk-3"}
            ]
        })))
        .mount(&server)
        .await;

    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(
            &account.primary_email,
            Arc::new(StaticTokenProvider("ms-token".to_string())),
        )
        .with_base_url(&base),
    )
    .expect("mail driver");

    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let (handle, join) = AccountCoordinator::spawn(
        account.id,
        Box::new(driver),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        CoordinatorConfig::default(),
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_idle(&dirty_rx).await;

    let threads = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 20,
            cursor: None,
        })
        .expect("list threads")
        .items;
    assert_eq!(threads.len(), 3);
    let thread_ids: Vec<_> = threads.iter().map(|t| t.id).collect();
    let projects_col = store
        .list_collections(account.id)
        .expect("collections")
        .into_iter()
        .find(|c| c.remote_id == "fld-projects")
        .expect("projects folder")
        .id;
    let trash_col = store
        .list_collections(account.id)
        .expect("collections")
        .into_iter()
        .find(|c| c.remote_id == "fld-trash")
        .expect("trash folder")
        .id;

    let expected_ids: BTreeSet<String> = ["msg-bulk-1", "msg-bulk-2", "msg-bulk-3"]
        .into_iter()
        .map(str::to_string)
        .collect();

    let take_moves = |moves: &Arc<Mutex<Vec<(String, String)>>>| {
        std::mem::take(&mut *moves.lock().expect("lock"))
    };

    for &tid in &thread_ids {
        store.mark_done_archive(account.id, tid).expect("done");
    }
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain done");
    let batch = take_moves(&moves);
    assert_eq!(batch.len(), 3);
    assert!(batch.iter().all(|(_, dest)| dest == "fld-archive"));
    assert_eq!(
        batch.into_iter().map(|(id, _)| id).collect::<BTreeSet<_>>(),
        expected_ids
    );

    for &tid in &thread_ids {
        store
            .move_thread(account.id, tid, projects_col, None)
            .expect("move");
    }
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain move");
    let batch = take_moves(&moves);
    assert_eq!(batch.len(), 3);
    assert!(batch.iter().all(|(_, dest)| dest == "fld-projects"));
    assert_eq!(
        batch.into_iter().map(|(id, _)| id).collect::<BTreeSet<_>>(),
        expected_ids
    );

    for &tid in &thread_ids {
        store.set_thread_spam(account.id, tid, true).expect("spam");
    }
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain spam");
    let batch = take_moves(&moves);
    assert_eq!(batch.len(), 3);
    assert!(batch.iter().all(|(_, dest)| dest == "fld-junk"));
    assert_eq!(
        batch.into_iter().map(|(id, _)| id).collect::<BTreeSet<_>>(),
        expected_ids
    );

    for &tid in &thread_ids {
        store.move_to_trash(account.id, tid).expect("trash");
    }
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain trash");
    let batch = take_moves(&moves);
    assert_eq!(batch.len(), 3);
    assert!(batch.iter().all(|(_, dest)| dest == "fld-trash"));
    assert_eq!(
        batch.into_iter().map(|(id, _)| id).collect::<BTreeSet<_>>(),
        expected_ids
    );

    for &tid in &thread_ids {
        store
            .untrash_thread(account.id, tid, true)
            .expect("untrash");
    }
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain untrash");
    let batch = take_moves(&moves);
    assert_eq!(batch.len(), 3);
    assert!(batch.iter().all(|(_, dest)| dest == "fld-inbox"));
    assert_eq!(
        batch.into_iter().map(|(id, _)| id).collect::<BTreeSet<_>>(),
        expected_ids
    );

    for &tid in &thread_ids {
        store
            .delete_thread_forever(account.id, tid)
            .expect("delete forever");
    }
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain delete forever");
    let deleted: BTreeSet<String> = std::mem::take(&mut *deletes.lock().expect("lock"))
        .into_iter()
        .collect();
    assert_eq!(deleted, expected_ids);

    // EmptyFolder on Trash lists and deletes every message currently in fld-trash.
    store
        .empty_collection(account.id, trash_col)
        .expect("empty trash");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain empty trash");
    let emptied: BTreeSet<String> = std::mem::take(&mut *deletes.lock().expect("lock"))
        .into_iter()
        .collect();
    assert_eq!(emptied, expected_ids);

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn mail_coordinator_untrash_and_spam_route_drafts_and_received_messages_cleanly() {
    use pigeon_store::FolderScope;
    use wiremock::matchers::path_regex;

    let server = MockServer::start().await;
    let base = format!("{}/v1.0", server.uri());
    let (_dir, store) = open_test_store();
    let account = microsoft_account("alex@contoso.example", "Work", Some("Alex Park"));
    store.upsert_account(&account).expect("upsert account");

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {"id": "fld-inbox", "displayName": "Inbox", "wellKnownName": "inbox", "childFolderCount": 0},
                {"id": "fld-archive", "displayName": "Archive", "wellKnownName": "archive", "childFolderCount": 0},
                {"id": "fld-sent", "displayName": "Sent Items", "wellKnownName": "sentitems", "childFolderCount": 0},
                {"id": "fld-drafts", "displayName": "Drafts", "wellKnownName": "drafts", "childFolderCount": 0},
                {"id": "fld-trash", "displayName": "Deleted Items", "wellKnownName": "deleteditems", "childFolderCount": 0},
                {"id": "fld-junk", "displayName": "Junk Email", "wellKnownName": "junkemail", "childFolderCount": 0}
            ]
        })))
        .mount(&server)
        .await;

    #[derive(Clone)]
    struct MockMsg {
        id: &'static str,
        conv_id: &'static str,
        folder: String,
        is_draft: bool,
        subject: &'static str,
        received: &'static str,
    }
    struct GraphState {
        messages: Vec<MockMsg>,
        moves: Vec<(String, String)>,
        synced_folder_snapshot: HashMap<String, Vec<String>>,
    }
    let state = Arc::new(Mutex::new(GraphState {
        messages: vec![
            MockMsg {
                id: "msg-standalone-draft",
                conv_id: "conv-standalone",
                folder: "fld-drafts".to_string(),
                is_draft: true,
                subject: "Standalone Graph Draft",
                received: "2026-12-24T10:00:00Z",
            },
            MockMsg {
                id: "msg-mixed-inbox",
                conv_id: "conv-mixed",
                folder: "fld-inbox".to_string(),
                is_draft: false,
                subject: "Mixed Graph Thread",
                received: "2026-12-24T10:01:00Z",
            },
            MockMsg {
                id: "msg-mixed-draft",
                conv_id: "conv-mixed",
                folder: "fld-drafts".to_string(),
                is_draft: true,
                subject: "Re: Mixed Graph Thread",
                received: "2026-12-24T10:02:00Z",
            },
        ],
        moves: Vec::new(),
        synced_folder_snapshot: HashMap::new(),
    }));

    struct StatefulDeltaResponder {
        folder: String,
        base: String,
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for StatefulDeltaResponder {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let mut guard = self.state.lock().expect("lock");
            let current: Vec<MockMsg> = guard
                .messages
                .iter()
                .filter(|m| m.folder == self.folder)
                .cloned()
                .collect();
            let current_ids: Vec<String> = current.iter().map(|m| m.id.to_string()).collect();
            let previous_ids = guard
                .synced_folder_snapshot
                .insert(self.folder.clone(), current_ids.clone())
                .unwrap_or_default();

            let mut value = Vec::new();
            for msg in &current {
                value.push(json!({
                    "id": msg.id,
                    "conversationId": msg.conv_id,
                    "parentFolderId": msg.folder,
                    "isRead": !msg.is_draft,
                    "isDraft": msg.is_draft,
                    "flag": {"flagStatus": "notFlagged"},
                    "receivedDateTime": msg.received
                }));
            }
            for old_id in previous_ids {
                if !current_ids.contains(&old_id) {
                    value.push(json!({
                        "id": old_id,
                        "@removed": {"reason": "deleted"}
                    }));
                }
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "value": value,
                "@odata.deltaLink": format!("{}/me/mailFolders/{}/messages/delta?deltatoken=next", self.base, self.folder)
            }))
        }
    }

    for folder in [
        "fld-inbox",
        "fld-archive",
        "fld-sent",
        "fld-drafts",
        "fld-trash",
        "fld-junk",
    ] {
        Mock::given(method("GET"))
            .and(path(format!(
                "/v1.0/me/mailFolders/{folder}/messages/delta"
            )))
            .respond_with(StatefulDeltaResponder {
                folder: folder.to_string(),
                base: base.clone(),
                state: Arc::clone(&state),
            })
            .mount(&server)
            .await;
    }

    struct FullMsgResponder {
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for FullMsgResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let msg_id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .unwrap_or_default();
            let guard = self.state.lock().expect("lock");
            let msg = guard
                .messages
                .iter()
                .find(|m| m.id == msg_id)
                .expect("known mock message");
            ResponseTemplate::new(200).set_body_json(json!({
                "id": msg.id,
                "conversationId": msg.conv_id,
                "parentFolderId": msg.folder,
                "internetMessageId": format!("<{}@contoso.example>", msg.id),
                "subject": msg.subject,
                "from": {"emailAddress": {"name": "Sender", "address": "sender@contoso.example"}},
                "toRecipients": [{"emailAddress": {"name": "Alex Park", "address": "alex@contoso.example"}}],
                "isRead": !msg.is_draft,
                "isDraft": msg.is_draft,
                "flag": {"flagStatus": "notFlagged"},
                "receivedDateTime": msg.received,
                "bodyPreview": msg.subject,
                "body": {"contentType": "text", "content": msg.subject},
                "attachments": []
            }))
        }
    }
    Mock::given(method("GET"))
        .and(path_regex(r"^/v1\.0/me/messages/msg-[a-z-]+$"))
        .respond_with(FullMsgResponder {
            state: Arc::clone(&state),
        })
        .mount(&server)
        .await;

    struct StatefulMoveResponder {
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for StatefulMoveResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let msg_id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .and_then(|rest| rest.strip_suffix("/move"))
                .unwrap_or_default()
                .to_string();
            let body: serde_json::Value = serde_json::from_slice(&req.body).expect("move json");
            let dest = body["destinationId"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let mut guard = self.state.lock().expect("lock");
            if let Some(msg) = guard.messages.iter_mut().find(|m| m.id == msg_id) {
                msg.folder = dest.clone();
            }
            guard.moves.push((msg_id.clone(), dest));
            ResponseTemplate::new(201).set_body_json(json!({"id": msg_id}))
        }
    }
    Mock::given(method("POST"))
        .and(path_regex(r"^/v1\.0/me/messages/msg-[a-z-]+/move$"))
        .respond_with(StatefulMoveResponder {
            state: Arc::clone(&state),
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders/fld-trash/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {"id": "msg-bulk-1"},
                {"id": "msg-bulk-2"},
                {"id": "msg-bulk-3"}
            ]
        })))
        .mount(&server)
        .await;

    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(
            &account.primary_email,
            Arc::new(StaticTokenProvider("ms-token".to_string())),
        )
        .with_base_url(&base),
    )
    .expect("mail driver");

    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let (handle, join) = AccountCoordinator::spawn(
        account.id,
        Box::new(driver),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        CoordinatorConfig::default(),
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_idle(&dirty_rx).await;

    let standalone_tid = store
        .list_folder_threads(FolderScope::Role(SystemRole::Drafts), None, 20, None)
        .expect("drafts")
        .items
        .into_iter()
        .find(|t| t.remote_thread_id.as_deref() == Some("conv-standalone"))
        .expect("standalone thread")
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
        .find(|t| t.remote_thread_id.as_deref() == Some("conv-mixed"))
        .expect("mixed thread")
        .id;

    // 1. Standalone draft: trash -> flush -> untrash(false) -> flush -> sync.
    store
        .move_to_trash(account.id, standalone_tid)
        .expect("trash standalone");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush standalone trash");
    store
        .untrash_thread(account.id, standalone_tid, false)
        .expect("untrash standalone");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush standalone untrash");
    handle.sync_now().await.expect("sync standalone");
    wait_for_idle(&dirty_rx).await;

    {
        let guard = state.lock().expect("lock");
        let standalone = guard
            .messages
            .iter()
            .find(|m| m.id == "msg-standalone-draft")
            .expect("exists");
        assert_eq!(standalone.folder, "fld-drafts");
    }
    let counts = store.count_mailbox_folders().expect("counts");
    assert_eq!(counts.drafts, 2);
    assert_eq!(counts.trash, 0);
    assert_eq!(counts.active_inbox, 1);

    // 2. Mixed thread: trash -> flush -> untrash(true) -> flush -> sync.
    store
        .move_to_trash(account.id, mixed_tid)
        .expect("trash mixed");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush mixed trash");
    store
        .untrash_thread(account.id, mixed_tid, true)
        .expect("untrash mixed");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush mixed untrash");
    handle.sync_now().await.expect("sync mixed untrash");
    wait_for_idle(&dirty_rx).await;

    {
        let guard = state.lock().expect("lock");
        let inbox_msg = guard
            .messages
            .iter()
            .find(|m| m.id == "msg-mixed-inbox")
            .expect("exists");
        let draft_msg = guard
            .messages
            .iter()
            .find(|m| m.id == "msg-mixed-draft")
            .expect("exists");
        assert_eq!(inbox_msg.folder, "fld-inbox");
        assert_eq!(draft_msg.folder, "fld-drafts");
    }
    let counts = store.count_mailbox_folders().expect("counts after mixed");
    assert_eq!(counts.active_inbox, 1);
    assert_eq!(counts.drafts, 2);
    assert_eq!(counts.trash, 0);

    // 3. Mixed thread spam -> moves both received message and reply draft to JunkEmail;
    //    unspam -> restores received message to Inbox and reply draft to Drafts.
    store
        .set_thread_spam(account.id, mixed_tid, true)
        .expect("spam mixed");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush mixed spam");
    {
        let guard = state.lock().expect("lock");
        assert_eq!(
            guard
                .messages
                .iter()
                .find(|m| m.id == "msg-mixed-inbox")
                .expect("exists")
                .folder,
            "fld-junk"
        );
        assert_eq!(
            guard
                .messages
                .iter()
                .find(|m| m.id == "msg-mixed-draft")
                .expect("exists")
                .folder,
            "fld-junk"
        );
    }

    store
        .set_thread_spam(account.id, mixed_tid, false)
        .expect("unspam mixed");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush mixed unspam");
    handle.sync_now().await.expect("sync after unspam");
    wait_for_idle(&dirty_rx).await;
    {
        let guard = state.lock().expect("lock");
        assert_eq!(
            guard
                .messages
                .iter()
                .find(|m| m.id == "msg-mixed-inbox")
                .expect("exists")
                .folder,
            "fld-inbox"
        );
        assert_eq!(
            guard
                .messages
                .iter()
                .find(|m| m.id == "msg-mixed-draft")
                .expect("exists")
                .folder,
            "fld-drafts"
        );
    }
    let counts = store.count_mailbox_folders().expect("counts after unspam");
    assert_eq!(counts.active_inbox, 1);
    assert_eq!(counts.drafts, 2);
    assert_eq!(counts.spam, 0);

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn mail_coordinator_split_conversations_preserve_out_of_scope_folders_and_restore_sent() {
    use pigeon_store::FolderScope;
    use wiremock::matchers::path_regex;

    let server = MockServer::start().await;
    let base = format!("{}/v1.0", server.uri());
    let (_dir, store) = open_test_store();
    let account = microsoft_account("alex@contoso.example", "Work", Some("Alex Park"));
    store.upsert_account(&account).expect("upsert account");

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {"id": "fld-inbox", "displayName": "Inbox", "wellKnownName": "inbox", "childFolderCount": 0},
                {"id": "fld-archive", "displayName": "Archive", "wellKnownName": "archive", "childFolderCount": 0},
                {"id": "fld-sent", "displayName": "Sent Items", "wellKnownName": "sentitems", "childFolderCount": 0},
                {"id": "fld-drafts", "displayName": "Drafts", "wellKnownName": "drafts", "childFolderCount": 0},
                {"id": "fld-trash", "displayName": "Deleted Items", "wellKnownName": "deleteditems", "childFolderCount": 0},
                {"id": "fld-junk", "displayName": "Junk Email", "wellKnownName": "junkemail", "childFolderCount": 0}
            ]
        })))
        .mount(&server)
        .await;

    #[derive(Clone)]
    struct MockMsg {
        id: &'static str,
        conv_id: &'static str,
        folder: String,
        is_draft: bool,
        from: &'static str,
        to: &'static str,
        subject: &'static str,
        received: &'static str,
    }
    struct GraphState {
        messages: Vec<MockMsg>,
        deleted: Vec<String>,
        moves: Vec<(String, String)>,
        synced_folder_snapshot: HashMap<String, Vec<String>>,
    }
    let state = Arc::new(Mutex::new(GraphState {
        messages: vec![
            // Conv A: Trash + Inbox + Archive (for DeleteForever from Trash)
            MockMsg {
                id: "msg-del-trash",
                conv_id: "conv-del-trash",
                folder: "fld-trash".to_string(),
                is_draft: false,
                from: "peer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Delete Trash Split",
                received: "2026-12-24T09:00:00Z",
            },
            MockMsg {
                id: "msg-del-inbox",
                conv_id: "conv-del-trash",
                folder: "fld-inbox".to_string(),
                is_draft: false,
                from: "peer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Re: Delete Trash Split",
                received: "2026-12-24T09:05:00Z",
            },
            MockMsg {
                id: "msg-del-archive",
                conv_id: "conv-del-trash",
                folder: "fld-archive".to_string(),
                is_draft: false,
                from: "peer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Re: Delete Trash Split",
                received: "2026-12-24T09:10:00Z",
            },
            // Conv B: Trash + Inbox + Archive (for Empty Trash)
            MockMsg {
                id: "msg-emp-trash",
                conv_id: "conv-emp-trash",
                folder: "fld-trash".to_string(),
                is_draft: false,
                from: "peer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Empty Trash Split",
                received: "2026-12-24T09:20:00Z",
            },
            MockMsg {
                id: "msg-emp-inbox",
                conv_id: "conv-emp-trash",
                folder: "fld-inbox".to_string(),
                is_draft: false,
                from: "peer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Re: Empty Trash Split",
                received: "2026-12-24T09:25:00Z",
            },
            MockMsg {
                id: "msg-emp-archive",
                conv_id: "conv-emp-trash",
                folder: "fld-archive".to_string(),
                is_draft: false,
                from: "peer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Re: Empty Trash Split",
                received: "2026-12-24T09:30:00Z",
            },
            // Conv C: Spam + Inbox (for DeleteForever from Spam)
            MockMsg {
                id: "msg-del-spam",
                conv_id: "conv-del-spam",
                folder: "fld-junk".to_string(),
                is_draft: false,
                from: "spammer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Delete Spam Split",
                received: "2026-12-24T09:40:00Z",
            },
            MockMsg {
                id: "msg-del-spam-inbox",
                conv_id: "conv-del-spam",
                folder: "fld-inbox".to_string(),
                is_draft: false,
                from: "peer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Re: Delete Spam Split",
                received: "2026-12-24T09:45:00Z",
            },
            // Conv D: Spam + Inbox (for Empty Spam)
            MockMsg {
                id: "msg-emp-spam",
                conv_id: "conv-emp-spam",
                folder: "fld-junk".to_string(),
                is_draft: false,
                from: "spammer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Empty Spam Split",
                received: "2026-12-24T09:50:00Z",
            },
            MockMsg {
                id: "msg-emp-spam-inbox",
                conv_id: "conv-emp-spam",
                folder: "fld-inbox".to_string(),
                is_draft: false,
                from: "peer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Re: Empty Spam Split",
                received: "2026-12-24T09:55:00Z",
            },
            // Conv E: Trash + Inbox + Archive (for Archive/Reopen scoping)
            MockMsg {
                id: "msg-tri-trash",
                conv_id: "conv-triage",
                folder: "fld-trash".to_string(),
                is_draft: false,
                from: "peer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Triage Split",
                received: "2026-12-24T10:00:00Z",
            },
            MockMsg {
                id: "msg-tri-inbox",
                conv_id: "conv-triage",
                folder: "fld-inbox".to_string(),
                is_draft: false,
                from: "peer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Re: Triage Split",
                received: "2026-12-24T10:05:00Z",
            },
            MockMsg {
                id: "msg-tri-archive",
                conv_id: "conv-triage",
                folder: "fld-archive".to_string(),
                is_draft: false,
                from: "peer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Re: Triage Split",
                received: "2026-12-24T10:10:00Z",
            },
            // Conv F: Trash + Archive (for Untrash scoping — must NOT move Archive to Inbox)
            MockMsg {
                id: "msg-unt-trash",
                conv_id: "conv-untrash-split",
                folder: "fld-trash".to_string(),
                is_draft: false,
                from: "peer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Untrash Split",
                received: "2026-12-24T10:20:00Z",
            },
            MockMsg {
                id: "msg-unt-archive",
                conv_id: "conv-untrash-split",
                folder: "fld-archive".to_string(),
                is_draft: false,
                from: "peer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Re: Untrash Split",
                received: "2026-12-24T10:25:00Z",
            },
            // Conv F2: Spam + Archive (for Unspam scoping — must NOT move Archive to Inbox)
            MockMsg {
                id: "msg-unsp-spam",
                conv_id: "conv-unspam-split",
                folder: "fld-junk".to_string(),
                is_draft: false,
                from: "spammer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Unspam Split",
                received: "2026-12-24T10:27:00Z",
            },
            MockMsg {
                id: "msg-unsp-archive",
                conv_id: "conv-unspam-split",
                folder: "fld-archive".to_string(),
                is_draft: false,
                from: "peer@fabrikam.example",
                to: "alex@contoso.example",
                subject: "Re: Unspam Split",
                received: "2026-12-24T10:28:00Z",
            },
            // Conv G: Sent + follow-up Draft -> Trash -> Untrash(false) -> SentItems + Drafts
            MockMsg {
                id: "msg-sent-orig",
                conv_id: "conv-sent-draft",
                folder: "fld-sent".to_string(),
                is_draft: false,
                from: "alex@contoso.example",
                to: "peer@fabrikam.example",
                subject: "Outbound Followup",
                received: "2026-12-24T10:30:00Z",
            },
            MockMsg {
                id: "msg-sent-draft",
                conv_id: "conv-sent-draft",
                folder: "fld-drafts".to_string(),
                is_draft: true,
                from: "alex@contoso.example",
                to: "peer@fabrikam.example",
                subject: "Re: Outbound Followup",
                received: "2026-12-24T10:35:00Z",
            },
        ],
        deleted: Vec::new(),
        moves: Vec::new(),
        synced_folder_snapshot: HashMap::new(),
    }));

    struct StatefulDeltaResponder {
        folder: String,
        base: String,
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for StatefulDeltaResponder {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let mut guard = self.state.lock().expect("lock");
            let current: Vec<MockMsg> = guard
                .messages
                .iter()
                .filter(|m| m.folder == self.folder)
                .cloned()
                .collect();
            let current_ids: Vec<String> = current.iter().map(|m| m.id.to_string()).collect();
            let previous_ids = guard
                .synced_folder_snapshot
                .insert(self.folder.clone(), current_ids.clone())
                .unwrap_or_default();

            let mut value = Vec::new();
            for msg in &current {
                value.push(json!({
                    "id": msg.id,
                    "conversationId": msg.conv_id,
                    "parentFolderId": msg.folder,
                    "isRead": true,
                    "isDraft": msg.is_draft,
                    "flag": {"flagStatus": "notFlagged"},
                    "receivedDateTime": msg.received
                }));
            }
            for old_id in previous_ids {
                if !current_ids.contains(&old_id) {
                    value.push(json!({
                        "id": old_id,
                        "@removed": {"reason": "deleted"}
                    }));
                }
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "value": value,
                "@odata.deltaLink": format!("{}/me/mailFolders/{}/messages/delta?deltatoken=next", self.base, self.folder)
            }))
        }
    }

    struct FolderListResponder {
        folder: String,
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for FolderListResponder {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let guard = self.state.lock().expect("lock");
            let value: Vec<serde_json::Value> = guard
                .messages
                .iter()
                .filter(|m| m.folder == self.folder)
                .map(|m| json!({"id": m.id}))
                .collect();
            ResponseTemplate::new(200).set_body_json(json!({ "value": value }))
        }
    }

    for folder in [
        "fld-inbox",
        "fld-archive",
        "fld-sent",
        "fld-drafts",
        "fld-trash",
        "fld-junk",
    ] {
        Mock::given(method("GET"))
            .and(path(format!(
                "/v1.0/me/mailFolders/{folder}/messages/delta"
            )))
            .respond_with(StatefulDeltaResponder {
                folder: folder.to_string(),
                base: base.clone(),
                state: Arc::clone(&state),
            })
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/v1.0/me/mailFolders/{folder}/messages")))
            .respond_with(FolderListResponder {
                folder: folder.to_string(),
                state: Arc::clone(&state),
            })
            .mount(&server)
            .await;
    }

    struct FullMsgResponder {
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for FullMsgResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let msg_id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .unwrap_or_default();
            let guard = self.state.lock().expect("lock");
            let msg = guard
                .messages
                .iter()
                .find(|m| m.id == msg_id)
                .expect("known mock message");
            ResponseTemplate::new(200).set_body_json(json!({
                "id": msg.id,
                "conversationId": msg.conv_id,
                "parentFolderId": msg.folder,
                "internetMessageId": format!("<{}@contoso.example>", msg.id),
                "subject": msg.subject,
                "from": {"emailAddress": {"address": msg.from}},
                "toRecipients": [{"emailAddress": {"address": msg.to}}],
                "isRead": true,
                "isDraft": msg.is_draft,
                "flag": {"flagStatus": "notFlagged"},
                "receivedDateTime": msg.received,
                "bodyPreview": msg.subject,
                "body": {"contentType": "text", "content": msg.subject},
                "attachments": []
            }))
        }
    }
    Mock::given(method("GET"))
        .and(path_regex(r"^/v1\.0/me/messages/msg-[a-z-]+$"))
        .respond_with(FullMsgResponder {
            state: Arc::clone(&state),
        })
        .mount(&server)
        .await;

    struct StatefulMoveResponder {
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for StatefulMoveResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let msg_id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .and_then(|rest| rest.strip_suffix("/move"))
                .unwrap_or_default()
                .to_string();
            let body: serde_json::Value = serde_json::from_slice(&req.body).expect("move json");
            let dest = body["destinationId"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let mut guard = self.state.lock().expect("lock");
            if let Some(msg) = guard.messages.iter_mut().find(|m| m.id == msg_id) {
                msg.folder = dest.clone();
            }
            guard.moves.push((msg_id.clone(), dest));
            ResponseTemplate::new(201).set_body_json(json!({"id": msg_id}))
        }
    }
    Mock::given(method("POST"))
        .and(path_regex(r"^/v1\.0/me/messages/msg-[a-z-]+/move$"))
        .respond_with(StatefulMoveResponder {
            state: Arc::clone(&state),
        })
        .mount(&server)
        .await;

    struct StatefulDeleteResponder {
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for StatefulDeleteResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let msg_id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .unwrap_or_default()
                .to_string();
            let mut guard = self.state.lock().expect("lock");
            guard.messages.retain(|m| m.id != msg_id);
            guard.deleted.push(msg_id);
            ResponseTemplate::new(204)
        }
    }
    Mock::given(method("DELETE"))
        .and(path_regex(r"^/v1\.0/me/messages/msg-[a-z-]+$"))
        .respond_with(StatefulDeleteResponder {
            state: Arc::clone(&state),
        })
        .mount(&server)
        .await;

    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(
            &account.primary_email,
            Arc::new(StaticTokenProvider("ms-token".to_string())),
        )
        .with_base_url(&base),
    )
    .expect("mail driver");

    let (dirty_tx, dirty_rx) = async_channel::bounded(128);
    let (handle, join) = AccountCoordinator::spawn(
        account.id,
        Box::new(driver),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        CoordinatorConfig::default(),
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_idle(&dirty_rx).await;

    let thread_by_conv = |conv: &str| {
        for scope in [
            FolderScope::Trash,
            FolderScope::Role(SystemRole::Spam),
            FolderScope::Role(SystemRole::Sent),
            FolderScope::Role(SystemRole::Archive),
        ] {
            if let Some(t) = store
                .list_folder_threads(scope, Some(account.id), 50, None)
                .expect("list")
                .items
                .into_iter()
                .find(|t| t.remote_thread_id.as_deref() == Some(conv))
            {
                return t.id;
            }
        }
        panic!("missing conversation {conv}");
    };

    let del_trash_tid = thread_by_conv("conv-del-trash");
    let del_spam_tid = thread_by_conv("conv-del-spam");
    let triage_tid = thread_by_conv("conv-triage");
    let untrash_split_tid = thread_by_conv("conv-untrash-split");
    let unspam_split_tid = thread_by_conv("conv-unspam-split");
    let sent_draft_tid = thread_by_conv("conv-sent-draft");

    let cols = store.list_collections(account.id).expect("collections");
    let trash_col = cols
        .iter()
        .find(|c| c.remote_id == "fld-trash")
        .expect("trash")
        .id;
    let junk_col = cols
        .iter()
        .find(|c| c.remote_id == "fld-junk")
        .expect("junk")
        .id;

    // 1. Archive & Reopen on Trash + Inbox + Archive split conversation must never touch Trash.
    store
        .mark_done_archive(account.id, triage_tid)
        .expect("archive triage split");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush archive");
    {
        let guard = state.lock().expect("lock");
        assert_eq!(
            guard.moves,
            vec![("msg-tri-inbox".to_string(), "fld-archive".to_string())]
        );
        assert_eq!(
            guard
                .messages
                .iter()
                .find(|m| m.id == "msg-tri-trash")
                .expect("trash")
                .folder,
            "fld-trash"
        );
    }

    state.lock().expect("lock").moves.clear();
    store
        .reopen_to_inbox(account.id, triage_tid)
        .expect("reopen triage split");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush reopen");
    {
        let guard = state.lock().expect("lock");
        let moved_ids: std::collections::BTreeSet<String> = guard
            .moves
            .iter()
            .map(|(id, dest)| {
                assert_eq!(dest, "fld-inbox");
                id.clone()
            })
            .collect();
        assert_eq!(
            moved_ids,
            ["msg-tri-archive", "msg-tri-inbox"]
                .into_iter()
                .map(str::to_string)
                .collect()
        );
        assert_eq!(
            guard
                .messages
                .iter()
                .find(|m| m.id == "msg-tri-trash")
                .expect("trash stays")
                .folder,
            "fld-trash"
        );
    }

    // 2. Untrash on Trash + Archive split conversation must NOT move Archive to Inbox.
    state.lock().expect("lock").moves.clear();
    store
        .untrash_thread(account.id, untrash_split_tid, true)
        .expect("untrash split");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush untrash split");
    {
        let guard = state.lock().expect("lock");
        assert_eq!(
            guard.moves,
            vec![("msg-unt-trash".to_string(), "fld-inbox".to_string())]
        );
        assert_eq!(
            guard
                .messages
                .iter()
                .find(|m| m.id == "msg-unt-archive")
                .expect("archive stays")
                .folder,
            "fld-archive"
        );
    }

    // 2b. Unspam on Spam + Archive split conversation must NOT move Archive to Inbox.
    state.lock().expect("lock").moves.clear();
    store
        .set_thread_spam(account.id, unspam_split_tid, false)
        .expect("unspam split");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush unspam split");
    {
        let guard = state.lock().expect("lock");
        assert_eq!(
            guard.moves,
            vec![("msg-unsp-spam".to_string(), "fld-inbox".to_string())]
        );
        assert_eq!(
            guard
                .messages
                .iter()
                .find(|m| m.id == "msg-unsp-archive")
                .expect("archive stays")
                .folder,
            "fld-archive"
        );
    }

    // 3. DeleteForever from Trash split conversation deletes ONLY msg-del-trash.
    store
        .delete_thread_forever(account.id, del_trash_tid)
        .expect("delete forever trash split");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush delete trash split");
    {
        let guard = state.lock().expect("lock");
        assert_eq!(guard.deleted, vec!["msg-del-trash".to_string()]);
        assert!(guard.messages.iter().any(|m| m.id == "msg-del-inbox"));
        assert!(guard.messages.iter().any(|m| m.id == "msg-del-archive"));
    }

    // 4. DeleteForever from Spam split conversation deletes ONLY msg-del-spam.
    state.lock().expect("lock").deleted.clear();
    store
        .delete_thread_forever(account.id, del_spam_tid)
        .expect("delete forever spam split");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush delete spam split");
    {
        let guard = state.lock().expect("lock");
        assert_eq!(guard.deleted, vec!["msg-del-spam".to_string()]);
        assert!(guard.messages.iter().any(|m| m.id == "msg-del-spam-inbox"));
    }

    // 5. Empty Trash deletes ONLY Trash messages; Inbox and Archive survive.
    state.lock().expect("lock").deleted.clear();
    store
        .empty_collection(account.id, trash_col)
        .expect("empty trash");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush empty trash");
    {
        let guard = state.lock().expect("lock");
        let deleted: std::collections::BTreeSet<String> = guard.deleted.iter().cloned().collect();
        assert_eq!(
            deleted,
            ["msg-emp-trash", "msg-tri-trash"]
                .into_iter()
                .map(str::to_string)
                .collect()
        );
        for survivor in [
            "msg-del-inbox",
            "msg-del-archive",
            "msg-emp-inbox",
            "msg-emp-archive",
            "msg-tri-inbox",
            "msg-tri-archive",
        ] {
            assert!(
                guard.messages.iter().any(|m| m.id == survivor),
                "survivor {survivor} must not be deleted by Empty Trash"
            );
        }
    }

    // 6. Empty Spam deletes ONLY Spam messages; Inbox survives.
    state.lock().expect("lock").deleted.clear();
    store
        .empty_collection(account.id, junk_col)
        .expect("empty spam");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush empty spam");
    {
        let guard = state.lock().expect("lock");
        assert_eq!(guard.deleted, vec!["msg-emp-spam".to_string()]);
        assert!(guard.messages.iter().any(|m| m.id == "msg-emp-spam-inbox"));
    }

    // 7. Sent + follow-up Draft -> Trash -> sync -> Untrash(false) -> sync -> SentItems + Drafts.
    store
        .move_to_trash(account.id, sent_draft_tid)
        .expect("trash sent+draft");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush trash sent+draft");
    handle.sync_now().await.expect("sync after trash");
    wait_for_idle(&dirty_rx).await;

    store
        .untrash_thread(account.id, sent_draft_tid, false)
        .expect("untrash sent+draft");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("flush untrash sent+draft");
    handle.sync_now().await.expect("sync after untrash");
    wait_for_idle(&dirty_rx).await;

    {
        let guard = state.lock().expect("lock");
        assert_eq!(
            guard
                .messages
                .iter()
                .find(|m| m.id == "msg-sent-orig")
                .expect("sent exists")
                .folder,
            "fld-sent"
        );
        assert_eq!(
            guard
                .messages
                .iter()
                .find(|m| m.id == "msg-sent-draft")
                .expect("draft exists")
                .folder,
            "fld-drafts"
        );
    }
    assert_eq!(
        store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Sent),
                Some(account.id),
                20,
                None
            )
            .expect("sent folder")
            .items
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![sent_draft_tid]
    );
    assert_eq!(
        store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Drafts),
                Some(account.id),
                20,
                None
            )
            .expect("drafts folder")
            .items
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![sent_draft_tid]
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn mail_coordinator_offline_and_inflight_archive_reopen_undo_and_muted_reply() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use pigeon_store::FolderScope;
    use wiremock::matchers::path_regex;

    #[derive(Clone)]
    struct MockMsg {
        id: String,
        conv_id: String,
        folder: String,
        from: &'static str,
        to: Vec<&'static str>,
        subject: String,
        received: &'static str,
    }

    #[derive(Default)]
    struct GraphState {
        messages: Vec<MockMsg>,
        moves: Vec<(String, String)>,
        synced_folder_snapshot: HashMap<String, Vec<String>>,
    }

    let server = MockServer::start().await;
    let base = format!("{}/v1.0", server.uri());
    let (_dir, store) = open_test_store();
    let account = microsoft_account("alex@contoso.example", "Work", Some("Alex Park"));
    store.upsert_account(&account).expect("upsert account");

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {"id": "fld-inbox", "displayName": "Inbox", "wellKnownName": "inbox", "childFolderCount": 0},
                {"id": "fld-archive", "displayName": "Archive", "wellKnownName": "archive", "childFolderCount": 0},
                {"id": "fld-sent", "displayName": "Sent Items", "wellKnownName": "sentitems", "childFolderCount": 0},
                {"id": "fld-drafts", "displayName": "Drafts", "wellKnownName": "drafts", "childFolderCount": 0},
                {"id": "fld-trash", "displayName": "Deleted Items", "wellKnownName": "deleteditems", "childFolderCount": 0},
                {"id": "fld-junk", "displayName": "Junk Email", "wellKnownName": "junkemail", "childFolderCount": 0}
            ]
        })))
        .mount(&server)
        .await;

    let state = Arc::new(Mutex::new(GraphState {
        messages: vec![
            MockMsg {
                id: "m-offline-arch".to_string(),
                conv_id: "c-offline-arch".to_string(),
                folder: "fld-inbox".to_string(),
                from: "peer@fabrikam.example",
                to: vec!["alex@contoso.example"],
                subject: "Offline Archive Undo".to_string(),
                received: "2026-12-24T09:00:00Z",
            },
            MockMsg {
                id: "m-bulk-1".to_string(),
                conv_id: "c-bulk-1".to_string(),
                folder: "fld-inbox".to_string(),
                from: "peer@fabrikam.example",
                to: vec!["alex@contoso.example"],
                subject: "Bulk One".to_string(),
                received: "2026-12-24T09:01:00Z",
            },
            MockMsg {
                id: "m-bulk-2".to_string(),
                conv_id: "c-bulk-2".to_string(),
                folder: "fld-inbox".to_string(),
                from: "peer@fabrikam.example",
                to: vec!["alex@contoso.example"],
                subject: "Bulk Two".to_string(),
                received: "2026-12-24T09:02:00Z",
            },
            MockMsg {
                id: "m-bulk-3".to_string(),
                conv_id: "c-bulk-3".to_string(),
                folder: "fld-inbox".to_string(),
                from: "peer@fabrikam.example",
                to: vec!["alex@contoso.example"],
                subject: "Bulk Three".to_string(),
                received: "2026-12-24T09:03:00Z",
            },
            MockMsg {
                id: "m-offline-reopen".to_string(),
                conv_id: "c-offline-reopen".to_string(),
                folder: "fld-archive".to_string(),
                from: "peer@fabrikam.example",
                to: vec!["alex@contoso.example"],
                subject: "Offline Reopen Undo".to_string(),
                received: "2026-12-24T09:04:00Z",
            },
            MockMsg {
                id: "m-muted-1".to_string(),
                conv_id: "c-muted".to_string(),
                folder: "fld-inbox".to_string(),
                from: "peer@fabrikam.example",
                to: vec!["alex@contoso.example", "team@contoso.example"],
                subject: "Noisy Thread".to_string(),
                received: "2026-12-24T09:05:00Z",
            },
        ],
        ..GraphState::default()
    }));

    struct StatefulDelta {
        folder: String,
        base: String,
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for StatefulDelta {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let mut guard = self.state.lock().expect("lock");
            let current: Vec<MockMsg> = guard
                .messages
                .iter()
                .filter(|m| m.folder == self.folder)
                .cloned()
                .collect();
            let ids: Vec<String> = current.iter().map(|m| m.id.clone()).collect();
            let prev = guard
                .synced_folder_snapshot
                .insert(self.folder.clone(), ids.clone())
                .unwrap_or_default();
            let mut value: Vec<serde_json::Value> = current
                .iter()
                .map(|m| {
                    json!({
                        "id": m.id,
                        "conversationId": m.conv_id,
                        "parentFolderId": m.folder,
                        "isRead": true,
                        "isDraft": false,
                        "flag": {"flagStatus": "notFlagged"},
                        "receivedDateTime": m.received
                    })
                })
                .collect();
            for old in prev {
                if !ids.contains(&old) {
                    value.push(json!({"id": old, "@removed": {"reason": "deleted"}}));
                }
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "value": value,
                "@odata.deltaLink": format!("{}/me/mailFolders/{}/messages/delta?deltatoken=next", self.base, self.folder)
            }))
        }
    }

    struct FullMsg {
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for FullMsg {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let msg_id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .unwrap_or_default();
            let guard = self.state.lock().expect("lock");
            let msg = guard
                .messages
                .iter()
                .find(|m| m.id == msg_id)
                .expect("known mock message");
            let to_recipients: Vec<serde_json::Value> = msg
                .to
                .iter()
                .map(|addr| json!({"emailAddress": {"address": addr}}))
                .collect();
            ResponseTemplate::new(200).set_body_json(json!({
                "id": msg.id,
                "conversationId": msg.conv_id,
                "parentFolderId": msg.folder,
                "internetMessageId": format!("<{}@contoso.example>", msg.id),
                "subject": msg.subject,
                "from": {"emailAddress": {"address": msg.from}},
                "toRecipients": to_recipients,
                "isRead": true,
                "isDraft": false,
                "flag": {"flagStatus": "notFlagged"},
                "receivedDateTime": msg.received,
                "bodyPreview": msg.subject,
                "body": {"contentType": "text", "content": msg.subject},
                "attachments": []
            }))
        }
    }

    let server_down = Arc::new(AtomicBool::new(false));
    let move_delay_ms = Arc::new(AtomicU64::new(0));
    let move_entered = Arc::new(tokio::sync::Notify::new());

    struct StatefulMove {
        state: Arc<Mutex<GraphState>>,
        down: Arc<AtomicBool>,
        delay_ms: Arc<AtomicU64>,
        entered: Arc<tokio::sync::Notify>,
    }
    impl Respond for StatefulMove {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            if self.down.load(Ordering::SeqCst) {
                return ResponseTemplate::new(503);
            }
            self.entered.notify_one();
            let msg_id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .and_then(|rest| rest.strip_suffix("/move"))
                .unwrap_or_default()
                .to_string();
            let body: serde_json::Value = serde_json::from_slice(&req.body).expect("move body");
            let dest = body["destinationId"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let mut guard = self.state.lock().expect("lock");
            if let Some(msg) = guard.messages.iter_mut().find(|m| m.id == msg_id) {
                msg.folder = dest.clone();
            }
            guard.moves.push((msg_id.clone(), dest));
            ResponseTemplate::new(201)
                .set_body_json(json!({"id": msg_id}))
                .set_delay(Duration::from_millis(self.delay_ms.load(Ordering::SeqCst)))
        }
    }

    for folder in [
        "fld-inbox",
        "fld-archive",
        "fld-sent",
        "fld-drafts",
        "fld-trash",
        "fld-junk",
    ] {
        Mock::given(method("GET"))
            .and(path(format!(
                "/v1.0/me/mailFolders/{folder}/messages/delta"
            )))
            .respond_with(StatefulDelta {
                folder: folder.to_string(),
                base: base.clone(),
                state: Arc::clone(&state),
            })
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path_regex(r"^/v1\.0/me/messages/[a-z0-9-]+$"))
        .respond_with(FullMsg {
            state: Arc::clone(&state),
        })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/v1\.0/me/messages/[a-z0-9-]+/move$"))
        .respond_with(StatefulMove {
            state: Arc::clone(&state),
            down: Arc::clone(&server_down),
            delay_ms: Arc::clone(&move_delay_ms),
            entered: Arc::clone(&move_entered),
        })
        .mount(&server)
        .await;

    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(
            &account.primary_email,
            Arc::new(StaticTokenProvider("tok".to_string())),
        )
        .with_base_url(&base),
    )
    .expect("driver");
    let (dirty_tx, dirty_rx) = async_channel::bounded(512);
    let (handle, join) = AccountCoordinator::spawn(
        account.id,
        Box::new(driver),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        CoordinatorConfig {
            base_backoff: Duration::from_millis(20),
            ..CoordinatorConfig::default()
        },
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_idle(&dirty_rx).await;

    let tid_for = |conv: &str| {
        for scope in [
            FolderScope::Role(SystemRole::Inbox),
            FolderScope::Role(SystemRole::Archive),
        ] {
            if let Some(t) = store
                .list_folder_threads(scope, Some(account.id), 50, None)
                .expect("list")
                .items
                .into_iter()
                .find(|t| t.remote_thread_id.as_deref() == Some(conv))
            {
                return t.id;
            }
        }
        panic!("missing {conv}");
    };
    let server_folder = |msg_id: &str| {
        state
            .lock()
            .expect("lock")
            .messages
            .iter()
            .find(|m| m.id == msg_id)
            .expect("msg")
            .folder
            .clone()
    };

    // 1. Offline Archive -> Undo (Reopen) -> reconnect -> ends in Inbox on server and locally.
    let offline_arch_tid = tid_for("c-offline-arch");
    server_down.store(true, Ordering::SeqCst);
    store
        .mark_done_archive(account.id, offline_arch_tid)
        .expect("archive offline");
    let _ = handle.flush_all_holds_and_drain().await;
    store
        .reopen_to_inbox(account.id, offline_arch_tid)
        .expect("undo archive while offline");
    server_down.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(30)).await;
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain offline archive undo");
    while dirty_rx.try_recv().is_ok() {}
    handle
        .sync_now()
        .await
        .expect("resync after offline archive undo");
    wait_for_idle(&dirty_rx).await;
    assert_eq!(server_folder("m-offline-arch"), "fld-inbox");
    let summary = store
        .get_thread_summary(offline_arch_tid)
        .expect("get")
        .expect("exists");
    assert!(summary.in_inbox && !summary.is_done_archived);

    // 2. Bulk Archive 3 conversations -> Undo while in-flight -> all 3 end in Inbox.
    let bulk_tids = [
        tid_for("c-bulk-1"),
        tid_for("c-bulk-2"),
        tid_for("c-bulk-3"),
    ];
    move_delay_ms.store(250, Ordering::SeqCst);
    for &tid in &bulk_tids {
        store
            .mark_done_archive(account.id, tid)
            .expect("bulk archive");
    }
    let flush_handle = handle.clone();
    let flush_task = tokio::spawn(async move {
        let _ = flush_handle.flush_all_holds_and_drain().await;
    });
    tokio::time::timeout(Duration::from_secs(5), move_entered.notified())
        .await
        .expect("archive request entered mock server");
    for &tid in &bulk_tids {
        store
            .reopen_to_inbox(account.id, tid)
            .expect("undo bulk archive in flight");
    }
    flush_task.await.expect("flush task");
    move_delay_ms.store(0, Ordering::SeqCst);
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain bulk undo");
    while dirty_rx.try_recv().is_ok() {}
    handle.sync_now().await.expect("resync after bulk undo");
    wait_for_idle(&dirty_rx).await;
    assert_eq!(
        [
            server_folder("m-bulk-1"),
            server_folder("m-bulk-2"),
            server_folder("m-bulk-3")
        ],
        ["fld-inbox", "fld-inbox", "fld-inbox"]
    );
    for &tid in &bulk_tids {
        let s = store.get_thread_summary(tid).expect("get").expect("exists");
        assert!(s.in_inbox && !s.is_done_archived);
    }

    // 3. Offline Reopen -> Undo (Archive) -> reconnect -> ends in Archive on server and locally.
    let offline_reopen_tid = tid_for("c-offline-reopen");
    server_down.store(true, Ordering::SeqCst);
    store
        .reopen_to_inbox(account.id, offline_reopen_tid)
        .expect("reopen offline");
    let _ = handle.flush_all_holds_and_drain().await;
    store
        .mark_done_archive(account.id, offline_reopen_tid)
        .expect("undo reopen while offline");
    server_down.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(30)).await;
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain offline reopen undo");
    while dirty_rx.try_recv().is_ok() {}
    handle
        .sync_now()
        .await
        .expect("resync after offline reopen undo");
    wait_for_idle(&dirty_rx).await;
    assert_eq!(server_folder("m-offline-reopen"), "fld-archive");
    let summary = store
        .get_thread_summary(offline_reopen_tid)
        .expect("get")
        .expect("exists");
    assert!(!summary.in_inbox && summary.is_done_archived);

    // 4. Muted conversation receives a new group reply -> auto-archives on Graph server and locally.
    let muted_tid = tid_for("c-muted");
    store
        .mute_thread(account.id, muted_tid, true)
        .expect("mute");
    store
        .mark_done_archive(account.id, muted_tid)
        .expect("archive muted");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain initial muted archive");
    assert_eq!(server_folder("m-muted-1"), "fld-archive");

    state.lock().expect("lock").messages.push(MockMsg {
        id: "m-muted-2".to_string(),
        conv_id: "c-muted".to_string(),
        folder: "fld-inbox".to_string(),
        from: "other@fabrikam.example",
        to: vec!["alex@contoso.example", "team@contoso.example"],
        subject: "Re: Noisy Thread".to_string(),
        received: "2026-12-24T09:10:00Z",
    });
    while dirty_rx.try_recv().is_ok() {}
    handle.sync_now().await.expect("sync muted reply");
    wait_for_idle(&dirty_rx).await;
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain muted auto-archive");
    assert_eq!(server_folder("m-muted-2"), "fld-archive");
    let muted_summary = store
        .get_thread_summary(muted_tid)
        .expect("get")
        .expect("exists");
    assert!(!muted_summary.in_inbox && muted_summary.is_done_archived);
    assert!(
        store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Archive),
                Some(account.id),
                50,
                None
            )
            .expect("archive list")
            .items
            .iter()
            .any(|t| t.id == muted_tid),
        "muted conversation must remain filed in local Archive"
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn mail_coordinator_offline_overlays_preserve_sent_inbox_soft_orphans_and_muted_coalesce() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use pigeon_store::FolderScope;
    use wiremock::matchers::path_regex;

    #[derive(Clone)]
    struct MockMsg {
        id: String,
        conv_id: String,
        folder: String,
        from: &'static str,
        to: Vec<&'static str>,
        subject: String,
        received: &'static str,
    }

    #[derive(Default)]
    struct GraphState {
        messages: Vec<MockMsg>,
        ops: Vec<(String, String)>,
        synced_folder_snapshot: HashMap<String, Vec<String>>,
    }

    let server = MockServer::start().await;
    let base = format!("{}/v1.0", server.uri());
    let (_dir, store) = open_test_store();
    let account = microsoft_account("alex@contoso.example", "Work", Some("Alex Park"));
    store.upsert_account(&account).expect("upsert account");

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {"id": "fld-inbox", "displayName": "Inbox", "wellKnownName": "inbox", "childFolderCount": 0},
                {"id": "fld-archive", "displayName": "Archive", "wellKnownName": "archive", "childFolderCount": 0},
                {"id": "fld-sent", "displayName": "Sent Items", "wellKnownName": "sentitems", "childFolderCount": 0},
                {"id": "fld-drafts", "displayName": "Drafts", "wellKnownName": "drafts", "childFolderCount": 0},
                {"id": "fld-trash", "displayName": "Deleted Items", "wellKnownName": "deleteditems", "childFolderCount": 0},
                {"id": "fld-junk", "displayName": "Junk Email", "wellKnownName": "junkemail", "childFolderCount": 0}
            ]
        })))
        .mount(&server)
        .await;

    const PEER: &str = "peer@fabrikam.example";
    const ME: &str = "alex@contoso.example";
    let mk = |id: &str,
              conv: &str,
              folder: &str,
              from: &'static str,
              to: Vec<&'static str>,
              t: &'static str| MockMsg {
        id: id.to_string(),
        conv_id: conv.to_string(),
        folder: folder.to_string(),
        from,
        to,
        subject: format!("Subj {conv}"),
        received: t,
    };

    let state = Arc::new(Mutex::new(GraphState {
        messages: vec![
            mk(
                "a1",
                "ca",
                "fld-inbox",
                PEER,
                vec![ME],
                "2026-12-24T09:00:00Z",
            ),
            mk(
                "b1",
                "cb",
                "fld-trash",
                PEER,
                vec![ME],
                "2026-12-24T09:00:00Z",
            ),
            mk(
                "b2",
                "cb",
                "fld-inbox",
                PEER,
                vec![ME],
                "2026-12-24T09:01:00Z",
            ),
            mk(
                "c1",
                "cc",
                "fld-inbox",
                PEER,
                vec![ME],
                "2026-12-24T09:00:00Z",
            ),
            mk(
                "c2",
                "cc",
                "fld-sent",
                ME,
                vec![PEER],
                "2026-12-24T09:01:00Z",
            ),
            mk(
                "d1",
                "cd",
                "fld-trash",
                PEER,
                vec![ME],
                "2026-12-24T09:00:00Z",
            ),
            mk(
                "d2",
                "cd",
                "fld-inbox",
                PEER,
                vec![ME],
                "2026-12-24T09:01:00Z",
            ),
            mk(
                "e1",
                "ce",
                "fld-inbox",
                PEER,
                vec![ME],
                "2026-12-24T09:00:00Z",
            ),
            mk(
                "e2",
                "ce",
                "fld-inbox",
                PEER,
                vec![ME],
                "2026-12-24T09:01:00Z",
            ),
            mk(
                "f1",
                "cf",
                "fld-inbox",
                PEER,
                vec![ME],
                "2026-12-24T09:00:00Z",
            ),
            mk(
                "f2",
                "cf",
                "fld-sent",
                ME,
                vec![PEER],
                "2026-12-24T09:01:00Z",
            ),
            mk(
                "g1",
                "cg",
                "fld-trash",
                PEER,
                vec![ME],
                "2026-12-24T09:00:00Z",
            ),
            mk(
                "g2",
                "cg",
                "fld-inbox",
                PEER,
                vec![ME],
                "2026-12-24T09:01:00Z",
            ),
            mk(
                "m1",
                "cm",
                "fld-inbox",
                PEER,
                vec![ME, "team@contoso.example"],
                "2026-12-24T09:00:00Z",
            ),
        ],
        ..GraphState::default()
    }));

    struct StatefulDelta {
        folder: String,
        base: String,
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for StatefulDelta {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let mut guard = self.state.lock().expect("lock");
            let current: Vec<MockMsg> = guard
                .messages
                .iter()
                .filter(|m| m.folder == self.folder)
                .cloned()
                .collect();
            let ids: Vec<String> = current.iter().map(|m| m.id.clone()).collect();
            let prev = guard
                .synced_folder_snapshot
                .insert(self.folder.clone(), ids.clone())
                .unwrap_or_default();
            let mut value: Vec<serde_json::Value> = current
                .iter()
                .filter(|m| !prev.contains(&m.id))
                .map(|m| {
                    json!({
                        "id": m.id,
                        "conversationId": m.conv_id,
                        "parentFolderId": m.folder,
                        "isRead": false,
                        "isDraft": false,
                        "flag": {"flagStatus": "notFlagged"},
                        "receivedDateTime": m.received
                    })
                })
                .collect();
            for old in prev {
                if !ids.contains(&old) {
                    value.push(json!({"id": old, "@removed": {"reason": "deleted"}}));
                }
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "value": value,
                "@odata.deltaLink": format!("{}/me/mailFolders/{}/messages/delta?deltatoken=next", self.base, self.folder)
            }))
        }
    }

    struct FullMsg {
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for FullMsg {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let msg_id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .unwrap_or_default();
            let guard = self.state.lock().expect("lock");
            let msg = guard
                .messages
                .iter()
                .find(|m| m.id == msg_id)
                .expect("known mock message");
            let to_recipients: Vec<serde_json::Value> = msg
                .to
                .iter()
                .map(|addr| json!({"emailAddress": {"address": addr}}))
                .collect();
            ResponseTemplate::new(200).set_body_json(json!({
                "id": msg.id,
                "conversationId": msg.conv_id,
                "parentFolderId": msg.folder,
                "internetMessageId": format!("<{}@contoso.example>", msg.id),
                "subject": msg.subject,
                "from": {"emailAddress": {"address": msg.from}},
                "toRecipients": to_recipients,
                "isRead": false,
                "isDraft": false,
                "flag": {"flagStatus": "notFlagged"},
                "receivedDateTime": msg.received,
                "bodyPreview": msg.subject,
                "body": {"contentType": "text", "content": msg.subject},
                "attachments": []
            }))
        }
    }

    let server_down = Arc::new(AtomicBool::new(false));
    let patch_down = Arc::new(AtomicBool::new(false));

    struct StatefulMove {
        state: Arc<Mutex<GraphState>>,
        down: Arc<AtomicBool>,
    }
    impl Respond for StatefulMove {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            if self.down.load(Ordering::SeqCst) {
                return ResponseTemplate::new(503);
            }
            let msg_id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .and_then(|rest| rest.strip_suffix("/move"))
                .unwrap_or_default()
                .to_string();
            let body: serde_json::Value = serde_json::from_slice(&req.body).expect("move body");
            let dest = body["destinationId"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let mut guard = self.state.lock().expect("lock");
            if let Some(msg) = guard.messages.iter_mut().find(|m| m.id == msg_id) {
                msg.folder = dest.clone();
            }
            guard.ops.push((msg_id.clone(), dest));
            ResponseTemplate::new(201).set_body_json(json!({"id": msg_id}))
        }
    }

    struct StatefulPatch {
        down: Arc<AtomicBool>,
    }
    impl Respond for StatefulPatch {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            if self.down.load(Ordering::SeqCst) {
                ResponseTemplate::new(503)
            } else {
                ResponseTemplate::new(200).set_body_json(json!({"id": "patched"}))
            }
        }
    }

    struct StatefulDelete {
        state: Arc<Mutex<GraphState>>,
        down: Arc<AtomicBool>,
    }
    impl Respond for StatefulDelete {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            if self.down.load(Ordering::SeqCst) {
                return ResponseTemplate::new(503);
            }
            let id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .unwrap_or_default()
                .to_string();
            let mut guard = self.state.lock().expect("lock");
            guard.messages.retain(|m| m.id != id);
            guard.ops.push((id, "DELETE".to_string()));
            ResponseTemplate::new(204)
        }
    }

    for folder in [
        "fld-inbox",
        "fld-archive",
        "fld-sent",
        "fld-drafts",
        "fld-trash",
        "fld-junk",
    ] {
        Mock::given(method("GET"))
            .and(path(format!(
                "/v1.0/me/mailFolders/{folder}/messages/delta"
            )))
            .respond_with(StatefulDelta {
                folder: folder.to_string(),
                base: base.clone(),
                state: Arc::clone(&state),
            })
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path_regex(r"^/v1\.0/me/messages/[a-z0-9-]+$"))
        .respond_with(FullMsg {
            state: Arc::clone(&state),
        })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/v1\.0/me/messages/[a-z0-9-]+/move$"))
        .respond_with(StatefulMove {
            state: Arc::clone(&state),
            down: Arc::clone(&server_down),
        })
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path_regex(r"^/v1\.0/me/messages/[a-z0-9-]+$"))
        .respond_with(StatefulPatch {
            down: Arc::clone(&patch_down),
        })
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path_regex(r"^/v1\.0/me/messages/[a-z0-9-]+$"))
        .respond_with(StatefulDelete {
            state: Arc::clone(&state),
            down: Arc::clone(&server_down),
        })
        .mount(&server)
        .await;

    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(
            &account.primary_email,
            Arc::new(StaticTokenProvider("tok".to_string())),
        )
        .with_base_url(&base),
    )
    .expect("driver");
    let (dirty_tx, dirty_rx) = async_channel::bounded(512);
    let (handle, join) = AccountCoordinator::spawn(
        account.id,
        Box::new(driver),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        CoordinatorConfig {
            base_backoff: Duration::from_millis(20),
            ..CoordinatorConfig::default()
        },
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_idle(&dirty_rx).await;

    let tid = |conv: &str| -> pigeon_core::model::ThreadId {
        let id: String = store
            .read_pool()
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT id FROM threads WHERE remote_thread_id = ?1",
                    [conv],
                    |r| r.get(0),
                )?)
            })
            .expect("tid");
        serde_json::from_value(json!(id)).expect("parse tid")
    };
    let local_state = |conv: &str| -> Vec<(String, String, bool)> {
        store
            .read_pool()
            .with_conn(|c| {
                let mut stmt = c.prepare(
                    "SELECT m.remote_id,
                            COALESCE((
                                SELECT group_concat(col.remote_id, '+')
                                FROM message_collections mc
                                JOIN collections col ON col.id = mc.collection_id
                                WHERE mc.message_id = m.id
                            ), 'NONE'),
                            m.orphaned_at_ms IS NOT NULL
                     FROM messages m
                     JOIN threads t ON t.id = m.thread_id
                     WHERE t.remote_thread_id = ?1
                     ORDER BY m.sent_at_ms ASC",
                )?;
                let rows = stmt
                    .query_map([conv], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .expect("local state")
    };
    let server_state = |conv: &str| -> Vec<(String, String)> {
        state
            .lock()
            .expect("lock")
            .messages
            .iter()
            .filter(|m| m.conv_id == conv)
            .map(|m| (m.id.clone(), m.folder.clone()))
            .collect()
    };
    let inbox_contains = |conv: &str| -> bool {
        store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Inbox),
                Some(account.id),
                50,
                None,
            )
            .expect("inbox list")
            .items
            .iter()
            .any(|t| t.remote_thread_id.as_deref() == Some(conv))
    };

    macro_rules! settle {
        () => {{
            tokio::time::sleep(Duration::from_millis(40)).await;
            while dirty_rx.try_recv().is_ok() {}
            handle.sync_now().await.expect("sync 1");
            wait_for_idle(&dirty_rx).await;
            handle.flush_all_holds_and_drain().await.expect("drain 1");
            while dirty_rx.try_recv().is_ok() {}
            handle.sync_now().await.expect("sync 2");
            wait_for_idle(&dirty_rx).await;
            handle.flush_all_holds_and_drain().await.expect("drain 2");
        }};
    }

    // S1: Offline Archive, new Inbox reply arrives, reconnect -> reply stays in Inbox locally & on server.
    server_down.store(true, Ordering::SeqCst);
    store
        .mark_done_archive(account.id, tid("ca"))
        .expect("archive ca");
    let _ = handle.flush_all_holds_and_drain().await;
    state.lock().expect("lock").messages.push(mk(
        "a2",
        "ca",
        "fld-inbox",
        PEER,
        vec![ME],
        "2026-12-25T09:00:00Z",
    ));
    server_down.store(false, Ordering::SeqCst);
    settle!();
    assert_eq!(
        server_state("ca"),
        vec![
            ("a1".to_string(), "fld-archive".to_string()),
            ("a2".to_string(), "fld-inbox".to_string()),
        ]
    );
    assert_eq!(
        local_state("ca"),
        vec![
            ("a1".to_string(), "fld-archive".to_string(), false),
            ("a2".to_string(), "fld-inbox".to_string(), false),
        ]
    );
    assert!(inbox_contains("ca"));

    // S2: Split Trash + Inbox, offline DeleteForever, new Inbox reply arrives -> live Inbox mail survives.
    server_down.store(true, Ordering::SeqCst);
    store
        .delete_thread_forever(account.id, tid("cb"))
        .expect("delete cb");
    let _ = handle.flush_all_holds_and_drain().await;
    state.lock().expect("lock").messages.push(mk(
        "b3",
        "cb",
        "fld-inbox",
        PEER,
        vec![ME],
        "2026-12-25T09:00:00Z",
    ));
    server_down.store(false, Ordering::SeqCst);
    settle!();
    assert_eq!(
        server_state("cb"),
        vec![
            ("b2".to_string(), "fld-inbox".to_string()),
            ("b3".to_string(), "fld-inbox".to_string()),
        ]
    );
    assert_eq!(
        local_state("cb"),
        vec![
            ("b2".to_string(), "fld-inbox".to_string(), false),
            ("b3".to_string(), "fld-inbox".to_string(), false),
        ]
    );
    assert!(inbox_contains("cb"));

    // S3: Inbox + Sent, offline Trash, new Inbox reply arrives, reconnect, then DeleteForever -> only c1 deleted.
    server_down.store(true, Ordering::SeqCst);
    store
        .move_to_trash(account.id, tid("cc"))
        .expect("trash cc");
    let _ = handle.flush_all_holds_and_drain().await;
    state.lock().expect("lock").messages.push(mk(
        "c3",
        "cc",
        "fld-inbox",
        PEER,
        vec![ME],
        "2026-12-25T09:00:00Z",
    ));
    server_down.store(false, Ordering::SeqCst);
    settle!();
    store
        .delete_thread_forever(account.id, tid("cc"))
        .expect("delete cc");
    settle!();
    assert_eq!(
        server_state("cc"),
        vec![
            ("c2".to_string(), "fld-sent".to_string()),
            ("c3".to_string(), "fld-inbox".to_string()),
        ]
    );
    assert_eq!(
        local_state("cc"),
        vec![
            ("c2".to_string(), "fld-sent".to_string(), false),
            ("c3".to_string(), "fld-inbox".to_string(), false),
        ]
    );

    // S4: Split Trash + Inbox, offline DeleteForever, then Archive -> Undo -> live Inbox mail survives.
    server_down.store(true, Ordering::SeqCst);
    store
        .delete_thread_forever(account.id, tid("cd"))
        .expect("delete cd");
    let _ = handle.flush_all_holds_and_drain().await;
    store
        .mark_done_archive(account.id, tid("cd"))
        .expect("archive cd");
    store
        .reopen_to_inbox(account.id, tid("cd"))
        .expect("undo archive cd");
    server_down.store(false, Ordering::SeqCst);
    settle!();
    assert_eq!(
        server_state("cd"),
        vec![("d2".to_string(), "fld-inbox".to_string())]
    );
    assert_eq!(
        local_state("cd"),
        vec![("d2".to_string(), "fld-inbox".to_string(), false)]
    );
    assert!(inbox_contains("cd"));

    // S5: Remote delete on another device, then Archive -> Undo -> deleted message stays soft-orphaned.
    state
        .lock()
        .expect("lock")
        .messages
        .retain(|m| m.id != "e2");
    settle!();
    store
        .mark_done_archive(account.id, tid("ce"))
        .expect("archive ce");
    store
        .reopen_to_inbox(account.id, tid("ce"))
        .expect("undo archive ce");
    settle!();
    assert_eq!(
        local_state("ce"),
        vec![
            ("e1".to_string(), "fld-inbox".to_string(), false),
            ("e2".to_string(), "NONE".to_string(), true),
        ]
    );
    assert_eq!(
        store
            .get_thread_detail(tid("ce"))
            .expect("detail ce")
            .expect("exists")
            .messages
            .len(),
        1
    );

    // S6: Offline MarkRead + Trash on Inbox + Sent -> reconnect -> DeleteForever deletes ONLY f1, never Sent f2.
    server_down.store(true, Ordering::SeqCst);
    patch_down.store(true, Ordering::SeqCst);
    store
        .set_unread(account.id, tid("cf"), false)
        .expect("read cf");
    store
        .move_to_trash(account.id, tid("cf"))
        .expect("trash cf");
    let _ = handle.flush_all_holds_and_drain().await;
    server_down.store(false, Ordering::SeqCst);
    patch_down.store(false, Ordering::SeqCst);
    settle!();
    store
        .delete_thread_forever(account.id, tid("cf"))
        .expect("delete cf");
    settle!();
    assert_eq!(
        server_state("cf"),
        vec![("f2".to_string(), "fld-sent".to_string())]
    );
    assert_eq!(
        local_state("cf"),
        vec![("f2".to_string(), "fld-sent".to_string(), false)]
    );

    // S7: Offline MarkRead + DeleteForever on split Trash + Inbox -> reconnect -> Inbox g2 survives.
    server_down.store(true, Ordering::SeqCst);
    patch_down.store(true, Ordering::SeqCst);
    store
        .set_unread(account.id, tid("cg"), false)
        .expect("read cg");
    store
        .delete_thread_forever(account.id, tid("cg"))
        .expect("delete cg");
    let _ = handle.flush_all_holds_and_drain().await;
    server_down.store(false, Ordering::SeqCst);
    patch_down.store(false, Ordering::SeqCst);
    settle!();
    assert_eq!(
        server_state("cg"),
        vec![("g2".to_string(), "fld-inbox".to_string())]
    );
    assert_eq!(
        local_state("cg"),
        vec![("g2".to_string(), "fld-inbox".to_string(), false)]
    );
    assert!(inbox_contains("cg"));

    // S8: Muted thread with offline Archive + MarkRead, then muted reply arrives -> coalesced Archive moves both m1 and m2.
    let cm_tid = tid("cm");
    store
        .mute_thread(account.id, cm_tid, true)
        .expect("mute cm");
    server_down.store(true, Ordering::SeqCst);
    patch_down.store(true, Ordering::SeqCst);
    store
        .mark_done_archive(account.id, cm_tid)
        .expect("archive cm");
    store
        .set_unread(account.id, cm_tid, false)
        .expect("read cm");
    state.lock().expect("lock").messages.push(mk(
        "m2",
        "cm",
        "fld-inbox",
        PEER,
        vec![ME, "team@contoso.example"],
        "2026-12-25T09:00:00Z",
    ));
    server_down.store(false, Ordering::SeqCst);
    patch_down.store(false, Ordering::SeqCst);
    settle!();
    assert_eq!(
        server_state("cm"),
        vec![
            ("m1".to_string(), "fld-archive".to_string()),
            ("m2".to_string(), "fld-archive".to_string()),
        ]
    );
    assert_eq!(
        local_state("cm"),
        vec![
            ("m1".to_string(), "fld-archive".to_string(), false),
            ("m2".to_string(), "fld-archive".to_string(), false),
        ]
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn mail_coordinator_reopen_snooze_preserves_sent_custom_and_orphans_remote_deletes_under_overlay()
 {
    use pigeon_store::FolderScope;
    use std::sync::atomic::{AtomicBool, Ordering};
    use wiremock::matchers::path_regex;

    const ME: &str = "alex@contoso.example";
    const PEER: &str = "peer@fabrikam.example";

    let server = MockServer::start().await;
    let base = format!("{}/v1.0", server.uri());
    let (_dir, store) = open_test_store();
    let account = microsoft_account(ME, "Work", Some("Alex Park"));
    store.upsert_account(&account).expect("upsert account");

    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {"id": "fld-inbox", "displayName": "Inbox", "wellKnownName": "inbox", "childFolderCount": 0},
                {"id": "fld-archive", "displayName": "Archive", "wellKnownName": "archive", "childFolderCount": 0},
                {"id": "fld-sent", "displayName": "Sent Items", "wellKnownName": "sentitems", "childFolderCount": 0},
                {"id": "fld-drafts", "displayName": "Drafts", "wellKnownName": "drafts", "childFolderCount": 0},
                {"id": "fld-trash", "displayName": "Deleted Items", "wellKnownName": "deleteditems", "childFolderCount": 0},
                {"id": "fld-junk", "displayName": "Junk Email", "wellKnownName": "junkemail", "childFolderCount": 0},
                {"id": "fld-projects", "displayName": "Projects", "childFolderCount": 0}
            ]
        })))
        .mount(&server)
        .await;

    #[derive(Clone)]
    struct MockMsg {
        id: String,
        conv_id: String,
        folder: String,
        from: &'static str,
        to: &'static str,
        received: &'static str,
    }
    #[derive(Default)]
    struct GraphState {
        messages: Vec<MockMsg>,
        moves: Vec<(String, String)>,
        synced_folder_snapshot: HashMap<String, Vec<String>>,
    }

    let mk = |id: &str,
              conv: &str,
              folder: &str,
              from: &'static str,
              to: &'static str,
              t: &'static str| MockMsg {
        id: id.to_string(),
        conv_id: conv.to_string(),
        folder: folder.to_string(),
        from,
        to,
        received: t,
    };

    let state = Arc::new(Mutex::new(GraphState {
        messages: vec![
            mk(
                "s-done-1",
                "c-sent-done",
                "fld-sent",
                ME,
                PEER,
                "2026-12-24T09:00:00Z",
            ),
            mk(
                "s-snz-1",
                "c-sent-snz",
                "fld-sent",
                ME,
                PEER,
                "2026-12-24T09:05:00Z",
            ),
            mk(
                "p-snz-1",
                "c-proj-snz",
                "fld-projects",
                PEER,
                ME,
                "2026-12-24T09:10:00Z",
            ),
            mk(
                "p-reopen-1",
                "c-proj-reopen",
                "fld-projects",
                PEER,
                ME,
                "2026-12-24T09:15:00Z",
            ),
            mk(
                "ts-trash-1",
                "c-trash-sent",
                "fld-trash",
                PEER,
                ME,
                "2026-12-24T09:20:00Z",
            ),
            mk(
                "ts-sent-1",
                "c-trash-sent",
                "fld-sent",
                ME,
                PEER,
                "2026-12-24T09:21:00Z",
            ),
            mk(
                "del-1",
                "c-remote-del",
                "fld-inbox",
                PEER,
                ME,
                "2026-12-24T09:30:00Z",
            ),
            mk(
                "del-2",
                "c-remote-del",
                "fld-inbox",
                PEER,
                ME,
                "2026-12-24T09:31:00Z",
            ),
            mk(
                "mv-1",
                "c-remote-mv",
                "fld-inbox",
                PEER,
                ME,
                "2026-12-24T09:40:00Z",
            ),
            mk(
                "mv-2",
                "c-remote-mv",
                "fld-inbox",
                PEER,
                ME,
                "2026-12-24T09:41:00Z",
            ),
        ],
        ..GraphState::default()
    }));

    struct StatefulDelta {
        folder: String,
        base: String,
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for StatefulDelta {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let mut guard = self.state.lock().expect("lock");
            let current: Vec<MockMsg> = guard
                .messages
                .iter()
                .filter(|m| m.folder == self.folder)
                .cloned()
                .collect();
            let ids: Vec<String> = current.iter().map(|m| m.id.clone()).collect();
            let prev = guard
                .synced_folder_snapshot
                .insert(self.folder.clone(), ids.clone())
                .unwrap_or_default();
            let mut value: Vec<serde_json::Value> = current
                .iter()
                .filter(|m| !prev.contains(&m.id))
                .map(|m| {
                    json!({
                        "id": m.id,
                        "conversationId": m.conv_id,
                        "parentFolderId": m.folder,
                        "isRead": true,
                        "isDraft": false,
                        "flag": {"flagStatus": "notFlagged"},
                        "receivedDateTime": m.received
                    })
                })
                .collect();
            for old in prev {
                if !ids.contains(&old) {
                    value.push(json!({"id": old, "@removed": {"reason": "deleted"}}));
                }
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "value": value,
                "@odata.deltaLink": format!("{}/me/mailFolders/{}/messages/delta?deltatoken=next", self.base, self.folder)
            }))
        }
    }

    struct FullMsg {
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for FullMsg {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let msg_id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .unwrap_or_default();
            let guard = self.state.lock().expect("lock");
            let Some(msg) = guard.messages.iter().find(|m| m.id == msg_id) else {
                return ResponseTemplate::new(404).set_body_json(json!({
                    "error": {"code": "ErrorItemNotFound", "message": "Item does not exist"}
                }));
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "id": msg.id,
                "conversationId": msg.conv_id,
                "parentFolderId": msg.folder,
                "internetMessageId": format!("<{}@contoso.example>", msg.id),
                "subject": format!("Subj {}", msg.conv_id),
                "from": {"emailAddress": {"address": msg.from}},
                "toRecipients": [{"emailAddress": {"address": msg.to}}],
                "isRead": true,
                "isDraft": false,
                "flag": {"flagStatus": "notFlagged"},
                "receivedDateTime": msg.received,
                "bodyPreview": msg.conv_id,
                "body": {"contentType": "text", "content": msg.conv_id},
                "attachments": []
            }))
        }
    }

    let server_down = Arc::new(AtomicBool::new(false));
    struct StatefulMove {
        state: Arc<Mutex<GraphState>>,
        down: Arc<AtomicBool>,
    }
    impl Respond for StatefulMove {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            if self.down.load(Ordering::SeqCst) {
                return ResponseTemplate::new(503);
            }
            let msg_id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .and_then(|rest| rest.strip_suffix("/move"))
                .unwrap_or_default()
                .to_string();
            let body: serde_json::Value = serde_json::from_slice(&req.body).expect("move body");
            let dest = body["destinationId"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let mut guard = self.state.lock().expect("lock");
            let Some(msg) = guard.messages.iter_mut().find(|m| m.id == msg_id) else {
                return ResponseTemplate::new(404);
            };
            msg.folder = dest.clone();
            guard.moves.push((msg_id.clone(), dest));
            ResponseTemplate::new(201).set_body_json(json!({"id": msg_id}))
        }
    }

    for folder in [
        "fld-inbox",
        "fld-archive",
        "fld-sent",
        "fld-drafts",
        "fld-trash",
        "fld-junk",
        "fld-projects",
    ] {
        Mock::given(method("GET"))
            .and(path(format!(
                "/v1.0/me/mailFolders/{folder}/messages/delta"
            )))
            .respond_with(StatefulDelta {
                folder: folder.to_string(),
                base: base.clone(),
                state: Arc::clone(&state),
            })
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path_regex(r"^/v1\.0/me/messages/[a-z0-9-]+$"))
        .respond_with(FullMsg {
            state: Arc::clone(&state),
        })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/v1\.0/me/messages/[a-z0-9-]+/move$"))
        .respond_with(StatefulMove {
            state: Arc::clone(&state),
            down: Arc::clone(&server_down),
        })
        .mount(&server)
        .await;

    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(
            &account.primary_email,
            Arc::new(StaticTokenProvider("tok".to_string())),
        )
        .with_base_url(&base),
    )
    .expect("driver");
    let (dirty_tx, dirty_rx) = async_channel::bounded(512);
    let (handle, join) = AccountCoordinator::spawn(
        account.id,
        Box::new(driver),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        CoordinatorConfig {
            base_backoff: Duration::from_millis(20),
            ..CoordinatorConfig::default()
        },
    );

    handle.sync_now().await.expect("initial sync");
    wait_for_idle(&dirty_rx).await;

    let cols = store.list_collections(account.id).expect("cols");
    let col_id = |remote: &str| cols.iter().find(|c| c.remote_id == remote).expect("col").id;
    let inbox_col = col_id("fld-inbox");
    let sent_col = col_id("fld-sent");
    let proj_col = col_id("fld-projects");

    let tid = |conv: &str| -> pigeon_core::model::ThreadId {
        let id: String = store
            .read_pool()
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT id FROM threads WHERE remote_thread_id = ?1",
                    [conv],
                    |r| r.get(0),
                )?)
            })
            .expect("tid");
        serde_json::from_value(json!(id)).expect("parse tid")
    };
    let local_state = |conv: &str| -> Vec<(String, String, bool)> {
        store
            .read_pool()
            .with_conn(|c| {
                let mut stmt = c.prepare(
                    "SELECT m.remote_id,
                            COALESCE((
                                SELECT group_concat(col.remote_id, '+')
                                FROM message_collections mc
                                JOIN collections col ON col.id = mc.collection_id
                                WHERE mc.message_id = m.id
                            ), 'NONE'),
                            m.orphaned_at_ms IS NOT NULL
                     FROM messages m
                     JOIN threads t ON t.id = m.thread_id
                     WHERE t.remote_thread_id = ?1
                     ORDER BY m.sent_at_ms ASC",
                )?;
                let rows = stmt
                    .query_map([conv], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .expect("local state")
    };
    let server_state = |conv: &str| -> Vec<(String, String)> {
        state
            .lock()
            .expect("lock")
            .messages
            .iter()
            .filter(|m| m.conv_id == conv)
            .map(|m| (m.id.clone(), m.folder.clone()))
            .collect()
    };

    macro_rules! settle {
        () => {{
            tokio::time::sleep(Duration::from_millis(30)).await;
            while dirty_rx.try_recv().is_ok() {}
            handle.sync_now().await.expect("sync 1");
            wait_for_idle(&dirty_rx).await;
            handle.flush_all_holds_and_drain().await.expect("drain 1");
            while dirty_rx.try_recv().is_ok() {}
            handle.sync_now().await.expect("sync 2");
            wait_for_idle(&dirty_rx).await;
        }};
    }

    // 1. Sent-only: Done -> Undo (offline and online) keeps Sent message in Sent Items.
    let sent_done_tid = tid("c-sent-done");
    server_down.store(true, Ordering::SeqCst);
    store
        .mark_done_archive(account.id, sent_done_tid)
        .expect("done offline");
    store
        .reopen_to_inbox(account.id, sent_done_tid)
        .expect("undo offline");
    server_down.store(false, Ordering::SeqCst);
    settle!();
    store
        .mark_done_archive(account.id, sent_done_tid)
        .expect("done online");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain done");
    store
        .reopen_to_inbox(account.id, sent_done_tid)
        .expect("undo online");
    settle!();
    assert_eq!(
        server_state("c-sent-done"),
        vec![("s-done-1".to_string(), "fld-sent".to_string())]
    );
    assert_eq!(
        local_state("c-sent-done"),
        vec![("s-done-1".to_string(), "fld-sent".to_string(), false)]
    );

    // 2. Sent-only: Snooze -> Undo (with Sent restore or UI Inbox restore) stays in Sent Items.
    let sent_snz_tid = tid("c-sent-snz");
    for restore in [vec![sent_col], vec![inbox_col]] {
        store
            .snooze_thread(
                account.id,
                sent_snz_tid,
                chrono::Utc::now() + chrono::Duration::hours(1),
                restore,
                chrono::Utc::now(),
            )
            .expect("snooze sent");
        store
            .unsnooze_thread(account.id, sent_snz_tid)
            .expect("undo snooze sent");
        settle!();
    }
    assert_eq!(
        server_state("c-sent-snz"),
        vec![("s-snz-1".to_string(), "fld-sent".to_string())]
    );
    assert_eq!(
        local_state("c-sent-snz"),
        vec![("s-snz-1".to_string(), "fld-sent".to_string(), false)]
    );

    // 3. Custom-folder: Snooze -> Undo stays in Projects.
    let proj_snz_tid = tid("c-proj-snz");
    for restore in [vec![proj_col], vec![inbox_col]] {
        store
            .snooze_thread(
                account.id,
                proj_snz_tid,
                chrono::Utc::now() + chrono::Duration::hours(1),
                restore,
                chrono::Utc::now(),
            )
            .expect("snooze custom");
        store
            .unsnooze_thread(account.id, proj_snz_tid)
            .expect("undo snooze custom");
        settle!();
    }
    assert_eq!(
        server_state("c-proj-snz"),
        vec![("p-snz-1".to_string(), "fld-projects".to_string())]
    );
    assert_eq!(
        local_state("c-proj-snz"),
        vec![("p-snz-1".to_string(), "fld-projects".to_string(), false)]
    );

    // 4. Custom-folder: Reopen -> Undo (Done) online stays in Projects (never Archive/Inbox).
    let proj_reopen_tid = tid("c-proj-reopen");
    store
        .reopen_to_inbox(account.id, proj_reopen_tid)
        .expect("reopen custom");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain reopen");
    store
        .mark_done_archive(account.id, proj_reopen_tid)
        .expect("undo reopen custom");
    settle!();
    assert_eq!(
        server_state("c-proj-reopen"),
        vec![("p-reopen-1".to_string(), "fld-projects".to_string())]
    );
    assert_eq!(
        local_state("c-proj-reopen"),
        vec![("p-reopen-1".to_string(), "fld-projects".to_string(), false)]
    );

    // 5. Trash + Sent split thread: Done -> Undo leaves Trash in Trash and Sent in Sent Items.
    let ts_tid = tid("c-trash-sent");
    store
        .mark_done_archive(account.id, ts_tid)
        .expect("done split");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain split done");
    store
        .reopen_to_inbox(account.id, ts_tid)
        .expect("undo split");
    settle!();
    assert_eq!(
        server_state("c-trash-sent"),
        vec![
            ("ts-trash-1".to_string(), "fld-trash".to_string()),
            ("ts-sent-1".to_string(), "fld-sent".to_string()),
        ]
    );
    assert_eq!(
        local_state("c-trash-sent"),
        vec![
            ("ts-trash-1".to_string(), "fld-trash".to_string(), false),
            ("ts-sent-1".to_string(), "fld-sent".to_string(), false),
        ]
    );
    assert!(
        state.lock().expect("lock").moves.is_empty(),
        "none of the Sent, custom-folder, or Trash+Sent Done/Reopen/Snooze flows should move mail on Graph"
    );

    // 6. [P2-2] Offline Archive on 2-message Inbox thread -> remote permanent delete of del-1
    //    (realistic Inbox-only @removed delta before drain) -> Undo -> del-1 stays orphaned/hidden
    //    and del-2 ends in Inbox on both server and local store.
    let remote_del_tid = tid("c-remote-del");
    server_down.store(true, Ordering::SeqCst);
    store
        .mark_done_archive(account.id, remote_del_tid)
        .expect("offline archive");
    let _ = handle.flush_all_holds_and_drain().await;
    state
        .lock()
        .expect("lock")
        .messages
        .retain(|m| m.id != "del-1");
    server_down.store(false, Ordering::SeqCst);
    settle!();
    store
        .reopen_to_inbox(account.id, remote_del_tid)
        .expect("undo archive after remote delete");
    settle!();
    assert_eq!(
        server_state("c-remote-del"),
        vec![("del-2".to_string(), "fld-inbox".to_string())]
    );
    assert_eq!(
        local_state("c-remote-del"),
        vec![
            ("del-1".to_string(), "NONE".to_string(), true),
            ("del-2".to_string(), "fld-inbox".to_string(), false),
        ]
    );
    assert_eq!(
        store
            .get_thread_detail(remote_del_tid)
            .expect("detail")
            .expect("exists")
            .messages
            .len(),
        1
    );
    assert!(
        store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Inbox),
                Some(account.id),
                50,
                None
            )
            .expect("inbox list")
            .items
            .iter()
            .any(|t| t.id == remote_del_tid)
    );

    // 7. Companion [P2-2]: Offline Archive on 2-message thread -> another device moves mv-1 to
    //    Archive (Inbox @removed + Archive upsert in same sync) -> mv-1 un-orphans cleanly in Archive
    //    and both mv-1 and mv-2 end in Archive.
    let remote_mv_tid = tid("c-remote-mv");
    server_down.store(true, Ordering::SeqCst);
    store
        .mark_done_archive(account.id, remote_mv_tid)
        .expect("offline archive mv");
    let _ = handle.flush_all_holds_and_drain().await;
    if let Some(m) = state
        .lock()
        .expect("lock")
        .messages
        .iter_mut()
        .find(|m| m.id == "mv-1")
    {
        m.folder = "fld-archive".to_string();
    }
    server_down.store(false, Ordering::SeqCst);
    settle!();
    assert_eq!(
        server_state("c-remote-mv"),
        vec![
            ("mv-1".to_string(), "fld-archive".to_string()),
            ("mv-2".to_string(), "fld-archive".to_string()),
        ]
    );
    assert_eq!(
        local_state("c-remote-mv"),
        vec![
            ("mv-1".to_string(), "fld-archive".to_string(), false),
            ("mv-2".to_string(), "fld-archive".to_string(), false),
        ]
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn mail_coordinator_bulk_done_push_undo_restored_draft_and_404_delete() {
    use pigeon_connector::driver::{
        AccountSyncDriver, MailStorePort, PullOutcome, PullScope, RealtimeWakeReason,
        RemoteAttachmentPayload, RemoteAttachmentRef, RemoteSearchQuery, SyncContext,
    };
    use pigeon_core::model::{
        AccountIdentity, BackfillOutcome, BackfillRequest, HydratedPayload, HydrationMode,
        RemoteCollection, RemoteMessageRef,
    };
    use std::collections::HashSet;
    use wiremock::matchers::path_regex;

    const ME: &str = "alex@contoso.example";
    const PEER: &str = "peer@fabrikam.example";

    #[derive(Clone)]
    struct MockMsg {
        id: String,
        conv_id: String,
        folder: String,
        is_draft: bool,
        is_read: bool,
        received: String,
    }
    #[derive(Default)]
    struct GraphState {
        messages: Vec<MockMsg>,
        synced: HashMap<String, Vec<String>>,
        fail_ids: HashSet<String>,
        throttle_429: bool,
        lost_reply_ids: HashSet<String>,
    }

    fn message_json(m: &MockMsg) -> serde_json::Value {
        json!({
            "id": m.id,
            "conversationId": m.conv_id,
            "parentFolderId": m.folder,
            "internetMessageId": format!("<{}@contoso.example>", m.id),
            "subject": format!("Subj {}", m.conv_id),
            "from": {"emailAddress": {"address": if m.is_draft { ME } else { PEER }}},
            "toRecipients": [{"emailAddress": {"address": ME}}],
            "isRead": m.is_read,
            "isDraft": m.is_draft,
            "flag": {"flagStatus": "notFlagged"},
            "receivedDateTime": m.received,
            "bodyPreview": m.conv_id,
            "body": {"contentType": "text", "content": m.conv_id},
            "attachments": []
        })
    }

    struct StatefulDelta {
        folder: String,
        base: String,
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for StatefulDelta {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let mut guard = self.state.lock().expect("lock");
            let current: Vec<MockMsg> = guard
                .messages
                .iter()
                .filter(|m| m.folder == self.folder)
                .cloned()
                .collect();
            let ids: Vec<String> = current.iter().map(|m| m.id.clone()).collect();
            let prev = guard
                .synced
                .insert(self.folder.clone(), ids.clone())
                .unwrap_or_default();
            let mut value: Vec<serde_json::Value> = current
                .iter()
                .filter(|m| !prev.contains(&m.id))
                .map(message_json)
                .collect();
            for old in prev {
                if !ids.contains(&old) {
                    value.push(json!({"id": old, "@removed": {"reason": "deleted"}}));
                }
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "value": value,
                "@odata.deltaLink": format!("{}/me/mailFolders/{}/messages/delta?deltatoken=next", self.base, self.folder)
            }))
        }
    }

    struct FullMsg(Arc<Mutex<GraphState>>);
    impl Respond for FullMsg {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .unwrap_or_default();
            match self
                .0
                .lock()
                .expect("lock")
                .messages
                .iter()
                .find(|m| m.id == id)
            {
                Some(m) => ResponseTemplate::new(200).set_body_json(message_json(m)),
                None => ResponseTemplate::new(404).set_body_json(json!({
                    "error": {"code": "ErrorItemNotFound", "message": "Item does not exist"}
                })),
            }
        }
    }

    struct StatefulMove(Arc<Mutex<GraphState>>);
    impl Respond for StatefulMove {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .and_then(|rest| rest.strip_suffix("/move"))
                .unwrap_or_default()
                .to_string();
            let body: serde_json::Value = serde_json::from_slice(&req.body).expect("move body");
            let dest = body["destinationId"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let mut guard = self.0.lock().expect("lock");
            if guard.fail_ids.contains(&id) || guard.fail_ids.contains("*") {
                if guard.throttle_429 {
                    return ResponseTemplate::new(429).insert_header("Retry-After", "1");
                }
                return ResponseTemplate::new(503);
            }
            let lost = guard.lost_reply_ids.contains(&id);
            let Some(msg) = guard.messages.iter_mut().find(|m| m.id == id) else {
                return ResponseTemplate::new(404).set_body_json(json!({
                    "error": {"code": "ErrorItemNotFound", "message": "Item does not exist"}
                }));
            };
            msg.folder = dest;
            if lost {
                return ResponseTemplate::new(503);
            }
            ResponseTemplate::new(201).set_body_json(json!({"id": id}))
        }
    }

    struct StatefulPatch(Arc<Mutex<GraphState>>);
    impl Respond for StatefulPatch {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .unwrap_or_default()
                .to_string();
            let body: serde_json::Value = serde_json::from_slice(&req.body).expect("patch body");
            let mut guard = self.0.lock().expect("lock");
            let Some(msg) = guard.messages.iter_mut().find(|m| m.id == id) else {
                return ResponseTemplate::new(404).set_body_json(json!({
                    "error": {"code": "ErrorItemNotFound", "message": "Item does not exist"}
                }));
            };
            if let Some(is_read) = body.get("isRead").and_then(|v| v.as_bool()) {
                msg.is_read = is_read;
            }
            ResponseTemplate::new(200).set_body_json(json!({"id": id}))
        }
    }

    struct PushGraphDriver {
        caps: ProviderCapabilities,
        inner: MicrosoftGraphMailDriver,
        wake_rx: async_channel::Receiver<()>,
    }

    #[async_trait]
    impl AccountSyncDriver for PushGraphDriver {
        fn capabilities(&self) -> &ProviderCapabilities {
            &self.caps
        }
        async fn verify_identity(&mut self) -> Result<AccountIdentity, ConnectorError> {
            self.inner.verify_identity().await
        }
        async fn list_collections(&mut self) -> Result<Vec<RemoteCollection>, ConnectorError> {
            self.inner.list_collections().await
        }
        async fn pull_delta(
            &mut self,
            context: &mut SyncContext<'_>,
            scope: PullScope,
        ) -> Result<PullOutcome, ConnectorError> {
            self.inner.pull_delta(context, scope).await
        }
        async fn backfill_window(
            &mut self,
            context: &mut SyncContext<'_>,
            request: BackfillRequest,
        ) -> Result<BackfillOutcome, ConnectorError> {
            self.inner.backfill_window(context, request).await
        }
        async fn hydrate_message(
            &mut self,
            target: &RemoteMessageRef,
            mode: HydrationMode,
        ) -> Result<HydratedPayload, ConnectorError> {
            self.inner.hydrate_message(target, mode).await
        }
        async fn fetch_attachment(
            &mut self,
            target: &RemoteMessageRef,
            attachment: &RemoteAttachmentRef,
        ) -> Result<RemoteAttachmentPayload, ConnectorError> {
            self.inner.fetch_attachment(target, attachment).await
        }
        async fn search_remote_messages(
            &mut self,
            context: &mut SyncContext<'_>,
            query: &RemoteSearchQuery,
            limit: usize,
        ) -> Result<Vec<String>, ConnectorError> {
            self.inner
                .search_remote_messages(context, query, limit)
                .await
        }
        async fn apply_mutation(
            &mut self,
            mutation: &pigeon_connector::driver::RemoteMutation,
        ) -> Result<pigeon_core::model::MutationReceipt, ConnectorError> {
            self.inner.apply_mutation(mutation).await
        }
        async fn apply_mutation_for_store(
            &mut self,
            mutation_ids: &[pigeon_core::model::MutationId],
            mutation: &pigeon_connector::driver::RemoteMutation,
            store: &dyn MailStorePort,
        ) -> Result<pigeon_core::model::MutationReceipt, ConnectorError> {
            self.inner
                .apply_mutation_for_store(mutation_ids, mutation, store)
                .await
        }
        async fn wait_for_realtime_wake(
            &mut self,
            cancel: tokio_util::sync::CancellationToken,
        ) -> Result<RealtimeWakeReason, ConnectorError> {
            tokio::select! {
                _ = cancel.cancelled() => Ok(RealtimeWakeReason::Cancelled),
                res = self.wake_rx.recv() => {
                    if res.is_err() {
                        std::future::pending::<()>().await;
                    }
                    Ok(RealtimeWakeReason::RemoteChangeDetected)
                }
            }
        }
        fn is_opportunistic_push(&self) -> bool {
            true
        }
    }

    async fn mount_graph_server(
        msgs: Vec<MockMsg>,
    ) -> (
        MockServer,
        String,
        Arc<Mutex<GraphState>>,
        tempfile::TempDir,
        PimStore,
        Account,
    ) {
        let server = MockServer::start().await;
        let base = format!("{}/v1.0", server.uri());
        let state = Arc::new(Mutex::new(GraphState {
            messages: msgs,
            ..GraphState::default()
        }));
        let folders = [
            ("fld-inbox", "Inbox", Some("inbox")),
            ("fld-archive", "Archive", Some("archive")),
            ("fld-sent", "Sent Items", Some("sentitems")),
            ("fld-drafts", "Drafts", Some("drafts")),
            ("fld-trash", "Deleted Items", Some("deleteditems")),
            ("fld-junk", "Junk Email", Some("junkemail")),
        ];
        let folder_values: Vec<serde_json::Value> = folders
            .iter()
            .map(|(id, name, well_known)| {
                let mut obj = json!({"id": id, "displayName": name, "childFolderCount": 0});
                if let Some(wk) = well_known {
                    obj["wellKnownName"] = json!(wk);
                }
                obj
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/v1.0/me/mailFolders"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": folder_values})))
            .mount(&server)
            .await;
        for (folder, _, _) in folders {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/v1.0/me/mailFolders/{folder}/messages/delta"
                )))
                .respond_with(StatefulDelta {
                    folder: folder.to_string(),
                    base: base.clone(),
                    state: Arc::clone(&state),
                })
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path_regex(r"^/v1\.0/me/messages/[a-z0-9-]+$"))
            .respond_with(FullMsg(Arc::clone(&state)))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path_regex(r"^/v1\.0/me/messages/[a-z0-9-]+/move$"))
            .respond_with(StatefulMove(Arc::clone(&state)))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path_regex(r"^/v1\.0/me/messages/[a-z0-9-]+$"))
            .respond_with(StatefulPatch(Arc::clone(&state)))
            .mount(&server)
            .await;

        let (dir, store) = open_test_store();
        let account = microsoft_account(ME, "Work", Some("Alex Park"));
        store.upsert_account(&account).expect("upsert account");
        (server, base, state, dir, store, account)
    }

    let tid_of = |store: &PimStore, conv: &str| -> pigeon_core::model::ThreadId {
        let id: String = store
            .read_pool()
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT id FROM threads WHERE remote_thread_id = ?1",
                    [conv],
                    |r| r.get(0),
                )?)
            })
            .expect("tid");
        serde_json::from_value(json!(id)).expect("parse tid")
    };
    let local_rows = |store: &PimStore, conv_prefix: &str| -> Vec<(String, String, bool)> {
        store
            .read_pool()
            .with_conn(|c| {
                let mut stmt = c.prepare(
                    "SELECT m.remote_id,
                            COALESCE((
                                SELECT group_concat(col.remote_id, '+')
                                FROM message_collections mc
                                JOIN collections col ON col.id = mc.collection_id
                                WHERE mc.message_id = m.id
                            ), 'NONE'),
                            m.orphaned_at_ms IS NOT NULL
                     FROM messages m
                     JOIN threads t ON t.id = m.thread_id
                     WHERE t.remote_thread_id LIKE ?1
                     ORDER BY m.remote_id ASC",
                )?;
                let rows = stmt
                    .query_map([format!("{conv_prefix}%")], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .expect("local rows")
    };

    // 1. [P1-1] Bulk 4-thread Done with 3rd move returning 503/429 + IDLE Inbox-only @removed push
    //    (both before and after Undo) keeps all 4 threads visible and restores all 4 to Inbox.
    for (throttle_429, push_after_undo) in [(true, false), (false, true)] {
        let msgs: Vec<MockMsg> = (1..=4)
            .map(|i| MockMsg {
                id: format!("b{i}"),
                conv_id: format!("c{i}"),
                folder: "fld-inbox".to_string(),
                is_draft: false,
                is_read: true,
                received: format!("2026-12-24T09:0{i}:00Z"),
            })
            .collect();
        let (_server, base, state, _dir, store, account) = mount_graph_server(msgs).await;
        let inner = MicrosoftGraphMailDriver::new(
            MicrosoftGraphMailConfig::new(
                &account.primary_email,
                Arc::new(StaticTokenProvider("tok".to_string())),
            )
            .with_base_url(&base),
        )
        .expect("driver");
        let (wake_tx, wake_rx) = async_channel::unbounded();
        let mut caps = ProviderCapabilities::microsoft_graph_default();
        caps.supports_push_idle = true;
        let (dirty_tx, dirty_rx) = async_channel::bounded(512);
        let (handle, join) = AccountCoordinator::spawn(
            account.id,
            Box::new(PushGraphDriver {
                caps,
                inner,
                wake_rx,
            }),
            Arc::new(PimStoreMailAdapter::new(store.clone())),
            dirty_tx,
            CoordinatorConfig {
                base_backoff: Duration::from_millis(20),
                max_backoff: Duration::from_millis(40),
                ..CoordinatorConfig::default()
            },
        );
        handle.sync_now().await.expect("initial sync");
        wait_for_idle(&dirty_rx).await;

        {
            let mut guard = state.lock().expect("lock");
            guard.fail_ids.insert("b3".to_string());
            guard.throttle_429 = throttle_429;
        }
        let tids: Vec<_> = (1..=4).map(|i| tid_of(&store, &format!("c{i}"))).collect();
        for &tid in &tids {
            store.mark_done_archive(account.id, tid).expect("done");
        }
        handle.flush_outbox().await.expect("flush done");

        let wait_paused_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !store
            .list_pending_mail_outbox(account.id)
            .expect("pending")
            .iter()
            .any(|m| m.status == pigeon_core::model::OutboxStatus::Paused)
        {
            assert!(
                tokio::time::Instant::now() < wait_paused_deadline,
                "bulk Done should pause when b3 fails"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        if !push_after_undo {
            while dirty_rx.try_recv().is_ok() {}
            wake_tx.send(()).await.expect("trigger inbox push");
            wait_for_idle(&dirty_rx).await;
        }
        for &tid in &tids {
            store.reopen_to_inbox(account.id, tid).expect("undo");
        }
        handle.flush_outbox().await.expect("flush undo");
        if push_after_undo {
            while dirty_rx.try_recv().is_ok() {}
            wake_tx
                .send(())
                .await
                .expect("trigger inbox push after undo");
            wait_for_idle(&dirty_rx).await;
        }

        // Neither b1 nor b2 may be soft-orphaned by the Inbox-only @removed push delta.
        for (id, _, orphaned) in local_rows(&store, "c") {
            assert!(
                !orphaned,
                "message {id} must not be orphaned by Inbox-only @removed push (throttle_429={throttle_429}, push_after_undo={push_after_undo})"
            );
        }

        {
            let mut guard = state.lock().expect("lock");
            guard.fail_ids.clear();
            guard.throttle_429 = false;
        }
        let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !store
            .list_pending_mail_outbox(account.id)
            .expect("pending")
            .is_empty()
        {
            assert!(
                tokio::time::Instant::now() < drain_deadline,
                "outbox did not drain"
            );
            let _ = handle.flush_all_holds_and_drain().await;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        while dirty_rx.try_recv().is_ok() {}
        handle.sync_now().await.expect("final sync");
        wait_for_idle(&dirty_rx).await;

        let mut server_folders: Vec<(String, String)> = state
            .lock()
            .expect("lock")
            .messages
            .iter()
            .map(|m| (m.id.clone(), m.folder.clone()))
            .collect();
        server_folders.sort();
        assert_eq!(
            server_folders,
            vec![
                ("b1".to_string(), "fld-inbox".to_string()),
                ("b2".to_string(), "fld-inbox".to_string()),
                ("b3".to_string(), "fld-inbox".to_string()),
                ("b4".to_string(), "fld-inbox".to_string()),
            ]
        );
        assert_eq!(
            local_rows(&store, "c"),
            vec![
                ("b1".to_string(), "fld-inbox".to_string(), false),
                ("b2".to_string(), "fld-inbox".to_string(), false),
                ("b3".to_string(), "fld-inbox".to_string(), false),
                ("b4".to_string(), "fld-inbox".to_string(), false),
            ]
        );

        handle.shutdown().await.expect("shutdown");
        let _ = join.await;
    }

    // 2. [P2-2] Restored draft (lost HTTP reply on move to Drafts, then Drafts upsert + Trash
    //    @removed delta) stays visible in Drafts and never orphans.
    // 3. Confirmed Graph 404 on move and on PATCH soft-orphans missing messages via
    //    deleted_remote_ids without failing surviving messages in the same thread.
    let (_server, base, state, _dir, store, account) = mount_graph_server(vec![
        MockMsg {
            id: "x1".to_string(),
            conv_id: "c-draft".to_string(),
            folder: "fld-trash".to_string(),
            is_draft: true,
            is_read: true,
            received: "2026-12-24T10:00:00Z".to_string(),
        },
        MockMsg {
            id: "d1".to_string(),
            conv_id: "c-404-move".to_string(),
            folder: "fld-inbox".to_string(),
            is_draft: false,
            is_read: true,
            received: "2026-12-24T10:01:00Z".to_string(),
        },
        MockMsg {
            id: "d2".to_string(),
            conv_id: "c-404-move".to_string(),
            folder: "fld-inbox".to_string(),
            is_draft: false,
            is_read: true,
            received: "2026-12-24T10:02:00Z".to_string(),
        },
        MockMsg {
            id: "p1".to_string(),
            conv_id: "c-404-patch".to_string(),
            folder: "fld-inbox".to_string(),
            is_draft: false,
            is_read: false,
            received: "2026-12-24T10:03:00Z".to_string(),
        },
        MockMsg {
            id: "p2".to_string(),
            conv_id: "c-404-patch".to_string(),
            folder: "fld-inbox".to_string(),
            is_draft: false,
            is_read: false,
            received: "2026-12-24T10:04:00Z".to_string(),
        },
    ])
    .await;
    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(
            &account.primary_email,
            Arc::new(StaticTokenProvider("tok".to_string())),
        )
        .with_base_url(&base),
    )
    .expect("driver");
    let (dirty_tx, dirty_rx) = async_channel::bounded(512);
    let (handle, join) = AccountCoordinator::spawn(
        account.id,
        Box::new(driver),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        CoordinatorConfig {
            base_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(40),
            ..CoordinatorConfig::default()
        },
    );
    handle.sync_now().await.expect("initial sync");
    wait_for_idle(&dirty_rx).await;

    // 2. Lost-reply Untrash of draft x1.
    let draft_tid = tid_of(&store, "c-draft");
    state
        .lock()
        .expect("lock")
        .lost_reply_ids
        .insert("x1".to_string());
    store
        .untrash_thread(account.id, draft_tid, true)
        .expect("untrash draft");
    let _ = handle.flush_all_holds_and_drain().await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    while dirty_rx.try_recv().is_ok() {}
    handle.sync_now().await.expect("sync after lost reply");
    wait_for_idle(&dirty_rx).await;
    state.lock().expect("lock").lost_reply_ids.clear();
    let _ = handle.flush_all_holds_and_drain().await;
    while dirty_rx.try_recv().is_ok() {}
    handle.sync_now().await.expect("final draft sync");
    wait_for_idle(&dirty_rx).await;
    assert_eq!(
        local_rows(&store, "c-draft"),
        vec![("x1".to_string(), "fld-drafts".to_string(), false)]
    );

    // 3a. 404 on move while Undo is queued behind paused Archive.
    let move_tid = tid_of(&store, "c-404-move");
    state.lock().expect("lock").fail_ids.insert("*".to_string());
    store
        .mark_done_archive(account.id, move_tid)
        .expect("archive paused");
    let _ = handle.flush_all_holds_and_drain().await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    store
        .reopen_to_inbox(account.id, move_tid)
        .expect("queue undo behind paused archive");
    {
        let mut guard = state.lock().expect("lock");
        guard.messages.retain(|m| m.id != "d1");
        guard.fail_ids.clear();
    }
    for _ in 0..3 {
        let _ = handle.flush_all_holds_and_drain().await;
        while dirty_rx.try_recv().is_ok() {}
        handle.sync_now().await.expect("sync 404 move");
        wait_for_idle(&dirty_rx).await;
    }
    assert_eq!(
        local_rows(&store, "c-404-move"),
        vec![
            ("d1".to_string(), "NONE".to_string(), true),
            ("d2".to_string(), "fld-inbox".to_string(), false),
        ]
    );

    // 3b. 404 on PATCH (SetReadState) soft-orphans p1 while marking p2 read.
    let patch_tid = tid_of(&store, "c-404-patch");
    state
        .lock()
        .expect("lock")
        .messages
        .retain(|m| m.id != "p1");
    store
        .set_unread(account.id, patch_tid, false)
        .expect("mark read");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain mark read");
    assert_eq!(
        local_rows(&store, "c-404-patch"),
        vec![
            ("p1".to_string(), "NONE".to_string(), true),
            ("p2".to_string(), "fld-inbox".to_string(), false),
        ]
    );
    assert!(
        state
            .lock()
            .expect("lock")
            .messages
            .iter()
            .find(|m| m.id == "p2")
            .expect("p2 on server")
            .is_read
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn mail_coordinator_graph_404_move_confirms_existence_and_unrelated_sent_delete_orphans() {
    use std::collections::HashSet;
    use wiremock::matchers::path_regex;

    const ME: &str = "alex@contoso.example";
    const PEER: &str = "peer@fabrikam.example";

    #[derive(Clone)]
    struct MockMsg {
        id: String,
        conv_id: String,
        folder: String,
        received: String,
    }
    #[derive(Default)]
    struct GraphState {
        messages: Vec<MockMsg>,
        synced: HashMap<String, Vec<String>>,
        fail_ids: HashSet<String>,
        gone_dest: Option<(String, String)>,
    }

    fn message_json(m: &MockMsg) -> serde_json::Value {
        json!({
            "id": m.id,
            "conversationId": m.conv_id,
            "parentFolderId": m.folder,
            "internetMessageId": format!("<{}@contoso.example>", m.id),
            "subject": format!("Subj {}", m.conv_id),
            "from": {"emailAddress": {"address": if m.folder == "fld-sent" { ME } else { PEER }}},
            "toRecipients": [{"emailAddress": {"address": ME}}],
            "isRead": true,
            "isDraft": false,
            "flag": {"flagStatus": "notFlagged"},
            "receivedDateTime": m.received,
            "bodyPreview": m.conv_id,
            "body": {"contentType": "text", "content": m.conv_id},
            "attachments": []
        })
    }

    struct StatefulDelta {
        folder: String,
        base: String,
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for StatefulDelta {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let mut guard = self.state.lock().expect("lock");
            let current: Vec<MockMsg> = guard
                .messages
                .iter()
                .filter(|m| m.folder == self.folder)
                .cloned()
                .collect();
            let ids: Vec<String> = current.iter().map(|m| m.id.clone()).collect();
            let prev = guard
                .synced
                .insert(self.folder.clone(), ids.clone())
                .unwrap_or_default();
            let mut value: Vec<serde_json::Value> = current
                .iter()
                .filter(|m| !prev.contains(&m.id))
                .map(message_json)
                .collect();
            for old in prev {
                if !ids.contains(&old) {
                    value.push(json!({"id": old, "@removed": {"reason": "deleted"}}));
                }
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "value": value,
                "@odata.deltaLink": format!("{}/me/mailFolders/{}/messages/delta?deltatoken=next", self.base, self.folder)
            }))
        }
    }

    struct FullMsg(Arc<Mutex<GraphState>>);
    impl Respond for FullMsg {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .unwrap_or_default();
            match self
                .0
                .lock()
                .expect("lock")
                .messages
                .iter()
                .find(|m| m.id == id)
            {
                Some(m) => ResponseTemplate::new(200).set_body_json(message_json(m)),
                None => ResponseTemplate::new(404).set_body_json(json!({
                    "error": {"code": "ErrorItemNotFound", "message": "Item does not exist"}
                })),
            }
        }
    }

    struct StatefulMove(Arc<Mutex<GraphState>>);
    impl Respond for StatefulMove {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .and_then(|rest| rest.strip_suffix("/move"))
                .unwrap_or_default()
                .to_string();
            let body: serde_json::Value = serde_json::from_slice(&req.body).expect("move body");
            let dest = body["destinationId"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let mut guard = self.0.lock().expect("lock");
            if guard.fail_ids.contains(&id) || guard.fail_ids.contains("*") {
                return ResponseTemplate::new(503);
            }
            if let Some((gone_folder, code)) = guard.gone_dest.clone()
                && dest == gone_folder
            {
                return ResponseTemplate::new(404).set_body_json(json!({
                    "error": {"code": code, "message": "Destination folder does not exist"}
                }));
            }
            let Some(msg) = guard.messages.iter_mut().find(|m| m.id == id) else {
                return ResponseTemplate::new(404).set_body_json(json!({
                    "error": {"code": "ErrorItemNotFound", "message": "Item does not exist"}
                }));
            };
            msg.folder = dest;
            ResponseTemplate::new(201).set_body_json(json!({"id": id}))
        }
    }

    async fn mount_server(
        msgs: Vec<MockMsg>,
    ) -> (
        MockServer,
        String,
        Arc<Mutex<GraphState>>,
        tempfile::TempDir,
        PimStore,
        Account,
    ) {
        let server = MockServer::start().await;
        let base = format!("{}/v1.0", server.uri());
        let state = Arc::new(Mutex::new(GraphState {
            messages: msgs,
            ..GraphState::default()
        }));
        let folders = [
            ("fld-inbox", "Inbox", Some("inbox")),
            ("fld-archive", "Archive", Some("archive")),
            ("fld-sent", "Sent Items", Some("sentitems")),
            ("fld-drafts", "Drafts", Some("drafts")),
            ("fld-trash", "Deleted Items", Some("deleteditems")),
            ("fld-junk", "Junk Email", Some("junkemail")),
            ("fld-proj", "Projects", None),
        ];
        let folder_values: Vec<serde_json::Value> = folders
            .iter()
            .map(|(id, name, well_known)| {
                let mut obj = json!({"id": id, "displayName": name, "childFolderCount": 0});
                if let Some(wk) = well_known {
                    obj["wellKnownName"] = json!(wk);
                }
                obj
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/v1.0/me/mailFolders"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": folder_values})))
            .mount(&server)
            .await;
        for (folder, _, _) in folders {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/v1.0/me/mailFolders/{folder}/messages/delta"
                )))
                .respond_with(StatefulDelta {
                    folder: folder.to_string(),
                    base: base.clone(),
                    state: Arc::clone(&state),
                })
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path_regex(r"^/v1\.0/me/messages/[a-z0-9-]+$"))
            .respond_with(FullMsg(Arc::clone(&state)))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path_regex(r"^/v1\.0/me/messages/[a-z0-9-]+/move$"))
            .respond_with(StatefulMove(Arc::clone(&state)))
            .mount(&server)
            .await;

        let (dir, store) = open_test_store();
        let account = microsoft_account(ME, "Work", Some("Alex Park"));
        store.upsert_account(&account).expect("upsert account");
        (server, base, state, dir, store, account)
    }

    let tid_of = |store: &PimStore, conv: &str| -> pigeon_core::model::ThreadId {
        let id: String = store
            .read_pool()
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT id FROM threads WHERE remote_thread_id = ?1",
                    [conv],
                    |r| r.get(0),
                )?)
            })
            .expect("tid");
        serde_json::from_value(json!(id)).expect("parse tid")
    };
    let local_rows = |store: &PimStore, conv: &str| -> Vec<(String, String, bool)> {
        store
            .read_pool()
            .with_conn(|c| {
                let mut stmt = c.prepare(
                    "SELECT m.remote_id,
                            COALESCE((
                                SELECT group_concat(col.remote_id, '+')
                                FROM message_collections mc
                                JOIN collections col ON col.id = mc.collection_id
                                WHERE mc.message_id = m.id
                            ), 'NONE'),
                            m.orphaned_at_ms IS NOT NULL
                     FROM messages m
                     JOIN threads t ON t.id = m.thread_id
                     WHERE t.remote_thread_id = ?1
                     ORDER BY m.remote_id ASC",
                )?;
                let rows = stmt
                    .query_map([conv], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .expect("local rows")
    };
    let col_id = |store: &PimStore, account: &Account, rid: &str| {
        store
            .list_collections(account.id)
            .expect("cols")
            .into_iter()
            .find(|c| c.remote_id == rid)
            .expect("col")
            .id
    };

    // 1. [P2-1] Move to a deleted destination folder returns 404 (ErrorFolderNotFound,
    //    ErrorToFolderNotFound, or ErrorItemNotFound), while GET /me/messages/{id}?$select=id
    //    returns 200 OK: move fails without hiding/orphaning the existing Inbox message.
    for code in [
        "ErrorFolderNotFound",
        "ErrorToFolderNotFound",
        "ErrorItemNotFound",
    ] {
        let (_server, base, state, _dir, store, account) = mount_server(vec![MockMsg {
            id: "m1".to_string(),
            conv_id: "c-dest-404".to_string(),
            folder: "fld-inbox".to_string(),
            received: "2026-12-24T10:01:00Z".to_string(),
        }])
        .await;
        let driver = MicrosoftGraphMailDriver::new(
            MicrosoftGraphMailConfig::new(
                &account.primary_email,
                Arc::new(StaticTokenProvider("tok".to_string())),
            )
            .with_base_url(&base),
        )
        .expect("driver");
        let (dirty_tx, dirty_rx) = async_channel::bounded(256);
        let (handle, join) = AccountCoordinator::spawn(
            account.id,
            Box::new(driver),
            Arc::new(PimStoreMailAdapter::new(store.clone())),
            dirty_tx,
            CoordinatorConfig {
                base_backoff: Duration::from_millis(20),
                max_backoff: Duration::from_millis(40),
                ..CoordinatorConfig::default()
            },
        );
        handle.sync_now().await.expect("initial sync");
        wait_for_idle(&dirty_rx).await;

        state.lock().expect("lock").gone_dest = Some(("fld-proj".to_string(), code.to_string()));
        let tid = tid_of(&store, "c-dest-404");
        store
            .move_thread(account.id, tid, col_id(&store, &account, "fld-proj"), None)
            .expect("queue move");
        let _ = handle.flush_all_holds_and_drain().await;
        while dirty_rx.try_recv().is_ok() {}
        handle.sync_now().await.expect("sync after failed move");
        wait_for_idle(&dirty_rx).await;

        assert_eq!(
            state.lock().expect("lock").messages[0].folder,
            "fld-inbox",
            "server copy must remain in Inbox for {code}"
        );
        assert_eq!(
            local_rows(&store, "c-dest-404"),
            vec![("m1".to_string(), "fld-inbox".to_string(), false)],
            "local copy must not be orphaned when move returns 404 {code} for an existing message"
        );

        handle.shutdown().await.expect("shutdown");
        let _ = join.await;
    }

    // 2. [P2-1] Companion: moving a 2-message thread where g1 was genuinely deleted (404 on BOTH
    //    POST .../move and GET /me/messages/g1?$select=id) soft-orphans g1 and moves g2 to Projects.
    // 3. [P3-1] Unrelated Sent message deleted elsewhere (Sent @removed delta) while Reopen is
    //    pending on the thread immediately soft-orphans Sent and keeps only the reopened message.
    let (_server, base, state, _dir, store, account) = mount_server(vec![
        MockMsg {
            id: "g1".to_string(),
            conv_id: "c-real-404".to_string(),
            folder: "fld-inbox".to_string(),
            received: "2026-12-24T10:02:00Z".to_string(),
        },
        MockMsg {
            id: "g2".to_string(),
            conv_id: "c-real-404".to_string(),
            folder: "fld-inbox".to_string(),
            received: "2026-12-24T10:03:00Z".to_string(),
        },
        MockMsg {
            id: "a1".to_string(),
            conv_id: "c-sent-del".to_string(),
            folder: "fld-archive".to_string(),
            received: "2026-12-24T10:04:00Z".to_string(),
        },
        MockMsg {
            id: "s1".to_string(),
            conv_id: "c-sent-del".to_string(),
            folder: "fld-sent".to_string(),
            received: "2026-12-24T10:05:00Z".to_string(),
        },
    ])
    .await;
    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(
            &account.primary_email,
            Arc::new(StaticTokenProvider("tok".to_string())),
        )
        .with_base_url(&base),
    )
    .expect("driver");
    let (dirty_tx, dirty_rx) = async_channel::bounded(256);
    let (handle, join) = AccountCoordinator::spawn(
        account.id,
        Box::new(driver),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        CoordinatorConfig {
            base_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(40),
            ..CoordinatorConfig::default()
        },
    );
    handle.sync_now().await.expect("initial sync");
    wait_for_idle(&dirty_rx).await;

    // 2. Confirmed 404 on g1 during Move to Projects.
    let real_404_tid = tid_of(&store, "c-real-404");
    state
        .lock()
        .expect("lock")
        .messages
        .retain(|m| m.id != "g1");
    store
        .move_thread(
            account.id,
            real_404_tid,
            col_id(&store, &account, "fld-proj"),
            None,
        )
        .expect("queue move");
    handle
        .flush_all_holds_and_drain()
        .await
        .expect("drain move");
    while dirty_rx.try_recv().is_ok() {}
    handle.sync_now().await.expect("sync real 404");
    wait_for_idle(&dirty_rx).await;
    assert_eq!(
        local_rows(&store, "c-real-404"),
        vec![
            ("g1".to_string(), "NONE".to_string(), true),
            ("g2".to_string(), "fld-proj".to_string(), false),
        ]
    );

    // 3. Sent message s1 deleted elsewhere while Reopen is pending on Archive message a1.
    let sent_del_tid = tid_of(&store, "c-sent-del");
    state.lock().expect("lock").fail_ids.insert("*".to_string());
    store
        .reopen_to_inbox(account.id, sent_del_tid)
        .expect("queue reopen");
    let _ = handle.flush_all_holds_and_drain().await;
    state
        .lock()
        .expect("lock")
        .messages
        .retain(|m| m.id != "s1");
    while dirty_rx.try_recv().is_ok() {}
    handle.sync_now().await.expect("sync sent delete");
    wait_for_idle(&dirty_rx).await;

    // Even before Reopen drains, s1 is not targeted by Reopen and must already be soft-orphaned.
    assert_eq!(
        local_rows(&store, "c-sent-del"),
        vec![
            ("a1".to_string(), "fld-inbox".to_string(), false),
            ("s1".to_string(), "NONE".to_string(), true),
        ]
    );
    assert_eq!(
        store
            .get_thread_detail(sent_del_tid)
            .expect("detail")
            .expect("exists")
            .messages
            .len(),
        1
    );

    state.lock().expect("lock").fail_ids.clear();
    for _ in 0..3 {
        let _ = handle.flush_all_holds_and_drain().await;
        while dirty_rx.try_recv().is_ok() {}
        handle.sync_now().await.expect("sync after reopen drain");
        wait_for_idle(&dirty_rx).await;
    }
    assert!(
        store
            .list_pending_mail_outbox(account.id)
            .expect("pending")
            .is_empty()
    );
    assert_eq!(
        local_rows(&store, "c-sent-del"),
        vec![
            ("a1".to_string(), "fld-inbox".to_string(), false),
            ("s1".to_string(), "NONE".to_string(), true),
        ]
    );
    assert_eq!(
        store
            .get_thread_detail(sent_del_tid)
            .expect("detail")
            .expect("exists")
            .messages
            .len(),
        1
    );

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

#[tokio::test]
async fn mail_coordinator_graph_refused_not_spam_before_archive_or_trash_keeps_spam_in_junk_only() {
    use pigeon_store::FolderScope;
    use wiremock::matchers::path_regex;

    const ME: &str = "alex@contoso.example";
    const PEER: &str = "peer@fabrikam.example";

    #[derive(Clone)]
    struct MockMsg {
        id: String,
        conv_id: String,
        folder: String,
        received: String,
    }
    #[derive(Default)]
    struct GraphState {
        messages: Vec<MockMsg>,
        synced: HashMap<String, Vec<String>>,
        forbid_move_ids: std::collections::HashSet<String>,
    }

    fn message_json(m: &MockMsg) -> serde_json::Value {
        json!({
            "id": m.id,
            "conversationId": m.conv_id,
            "parentFolderId": m.folder,
            "internetMessageId": format!("<{}@contoso.example>", m.id),
            "subject": format!("Subj {}", m.conv_id),
            "from": {"emailAddress": {"address": PEER}},
            "toRecipients": [{"emailAddress": {"address": ME}}],
            "isRead": true,
            "isDraft": false,
            "flag": {"flagStatus": "notFlagged"},
            "receivedDateTime": m.received,
            "bodyPreview": m.conv_id,
            "body": {"contentType": "text", "content": m.conv_id},
            "attachments": []
        })
    }

    struct StatefulDelta {
        folder: String,
        base: String,
        state: Arc<Mutex<GraphState>>,
    }
    impl Respond for StatefulDelta {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let mut guard = self.state.lock().expect("lock");
            let current: Vec<MockMsg> = guard
                .messages
                .iter()
                .filter(|m| m.folder == self.folder)
                .cloned()
                .collect();
            let ids: Vec<String> = current.iter().map(|m| m.id.clone()).collect();
            let prev = guard
                .synced
                .insert(self.folder.clone(), ids.clone())
                .unwrap_or_default();
            let mut value: Vec<serde_json::Value> = current
                .iter()
                .filter(|m| !prev.contains(&m.id))
                .map(message_json)
                .collect();
            for old in prev {
                if !ids.contains(&old) {
                    value.push(json!({"id": old, "@removed": {"reason": "deleted"}}));
                }
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "value": value,
                "@odata.deltaLink": format!("{}/me/mailFolders/{}/messages/delta?deltatoken=next", self.base, self.folder)
            }))
        }
    }

    struct FullMsg(Arc<Mutex<GraphState>>);
    impl Respond for FullMsg {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .unwrap_or_default();
            match self
                .0
                .lock()
                .expect("lock")
                .messages
                .iter()
                .find(|m| m.id == id)
            {
                Some(m) => ResponseTemplate::new(200).set_body_json(message_json(m)),
                None => ResponseTemplate::new(404).set_body_json(json!({
                    "error": {"code": "ErrorItemNotFound", "message": "Item does not exist"}
                })),
            }
        }
    }

    struct StatefulMove(Arc<Mutex<GraphState>>);
    impl Respond for StatefulMove {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let id = req
                .url
                .path()
                .strip_prefix("/v1.0/me/messages/")
                .and_then(|rest| rest.strip_suffix("/move"))
                .unwrap_or_default()
                .to_string();
            let body: serde_json::Value = serde_json::from_slice(&req.body).expect("move body");
            let dest = body["destinationId"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let mut guard = self.0.lock().expect("lock");
            if guard.forbid_move_ids.contains(&id) {
                return ResponseTemplate::new(403).set_body_json(json!({
                    "error": {"code": "ErrorAccessDenied", "message": "Access is denied."}
                }));
            }
            let Some(msg) = guard.messages.iter_mut().find(|m| m.id == id) else {
                return ResponseTemplate::new(404).set_body_json(json!({
                    "error": {"code": "ErrorItemNotFound", "message": "Item does not exist"}
                }));
            };
            msg.folder = dest;
            ResponseTemplate::new(201).set_body_json(json!({"id": id}))
        }
    }

    let folders = [
        ("fld-inbox", "Inbox", Some("inbox")),
        ("fld-archive", "Archive", Some("archive")),
        ("fld-sent", "Sent Items", Some("sentitems")),
        ("fld-drafts", "Drafts", Some("drafts")),
        ("fld-trash", "Deleted Items", Some("deleteditems")),
        ("fld-junk", "Junk Email", Some("junkemail")),
    ];

    for (use_trash, expected_parent_folder, expected_parent_scope) in [
        (false, "fld-archive", FolderScope::Role(SystemRole::Archive)),
        (true, "fld-trash", FolderScope::Trash),
    ] {
        let server = MockServer::start().await;
        let base = format!("{}/v1.0", server.uri());
        let state = Arc::new(Mutex::new(GraphState {
            messages: vec![
                MockMsg {
                    id: "m-inbox".to_string(),
                    conv_id: "c-refused-not-spam".to_string(),
                    folder: "fld-inbox".to_string(),
                    received: "2026-12-24T10:00:00Z".to_string(),
                },
                MockMsg {
                    id: "m-spam".to_string(),
                    conv_id: "c-refused-not-spam".to_string(),
                    folder: "fld-junk".to_string(),
                    received: "2026-12-24T10:05:00Z".to_string(),
                },
            ],
            forbid_move_ids: std::collections::HashSet::from(["m-spam".to_string()]),
            ..GraphState::default()
        }));

        let folder_values: Vec<serde_json::Value> = folders
            .iter()
            .map(|(id, name, well_known)| {
                let mut obj = json!({"id": id, "displayName": name, "childFolderCount": 0});
                if let Some(wk) = well_known {
                    obj["wellKnownName"] = json!(wk);
                }
                obj
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/v1.0/me/mailFolders"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": folder_values})))
            .mount(&server)
            .await;
        for (folder, _, _) in folders {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/v1.0/me/mailFolders/{folder}/messages/delta"
                )))
                .respond_with(StatefulDelta {
                    folder: folder.to_string(),
                    base: base.clone(),
                    state: Arc::clone(&state),
                })
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path_regex(r"^/v1\.0/me/messages/[a-z0-9-]+$"))
            .respond_with(FullMsg(Arc::clone(&state)))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path_regex(r"^/v1\.0/me/messages/[a-z0-9-]+/move$"))
            .respond_with(StatefulMove(Arc::clone(&state)))
            .mount(&server)
            .await;

        let (_dir, store) = open_test_store();
        let account = microsoft_account(ME, "Work", Some("Alex Park"));
        store.upsert_account(&account).expect("upsert account");

        let driver = MicrosoftGraphMailDriver::new(
            MicrosoftGraphMailConfig::new(
                &account.primary_email,
                Arc::new(StaticTokenProvider("tok".to_string())),
            )
            .with_base_url(&base),
        )
        .expect("driver");
        let (dirty_tx, dirty_rx) = async_channel::bounded(256);
        let (handle, join) = AccountCoordinator::spawn(
            account.id,
            Box::new(driver),
            Arc::new(PimStoreMailAdapter::new(store.clone())),
            dirty_tx,
            CoordinatorConfig {
                base_backoff: Duration::from_millis(20),
                max_backoff: Duration::from_millis(40),
                ..CoordinatorConfig::default()
            },
        );
        handle.sync_now().await.expect("initial sync");
        wait_for_idle(&dirty_rx).await;

        let inbox_before = store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Inbox),
                Some(account.id),
                20,
                None,
            )
            .expect("inbox before")
            .items;
        let junk_before = store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Spam),
                Some(account.id),
                20,
                None,
            )
            .expect("junk before")
            .items;
        assert_eq!(inbox_before.len(), 1);
        assert_eq!(junk_before.len(), 1);
        assert_ne!(inbox_before[0].id, junk_before[0].id);

        store
            .set_thread_spam(account.id, junk_before[0].id, false)
            .expect("queue not spam");
        let merged = store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Inbox),
                Some(account.id),
                20,
                None,
            )
            .expect("merged inbox")
            .items;
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].message_count, 2);

        if use_trash {
            store
                .move_to_trash(account.id, merged[0].id)
                .expect("queue trash");
        } else {
            store
                .mark_done_archive(account.id, merged[0].id)
                .expect("queue archive");
        }

        let _ = handle.flush_all_holds_and_drain().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !store
            .list_pending_mail_outbox(account.id)
            .expect("pending")
            .is_empty()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "outbox did not drain for use_trash={use_trash}"
            );
            let _ = handle.flush_all_holds_and_drain().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        while dirty_rx.try_recv().is_ok() {}
        handle.sync_now().await.expect("delta sync after drain");
        wait_for_idle(&dirty_rx).await;

        let server_folders: HashMap<String, String> = state
            .lock()
            .expect("lock")
            .messages
            .iter()
            .map(|m| (m.id.clone(), m.folder.clone()))
            .collect();
        assert_eq!(
            server_folders.get("m-inbox").map(String::as_str),
            Some(expected_parent_folder)
        );
        assert_eq!(
            server_folders.get("m-spam").map(String::as_str),
            Some("fld-junk")
        );

        let local_folders: Vec<(String, Vec<String>, bool)> = store
            .read_pool()
            .with_conn(|c| {
                let mut stmt = c.prepare(
                    "SELECT m.remote_id,
                            COALESCE((
                                SELECT group_concat(col.remote_id, '+')
                                FROM (
                                    SELECT col.remote_id
                                    FROM message_collections mc
                                    JOIN collections col ON col.id = mc.collection_id
                                    WHERE mc.message_id = m.id
                                    ORDER BY col.remote_id ASC
                                ) col
                            ), 'NONE'),
                            m.orphaned_at_ms IS NOT NULL
                     FROM messages m
                     WHERE m.account_id = ?1
                     ORDER BY m.remote_id ASC",
                )?;
                let rows = stmt
                    .query_map([account.id.to_string()], |r| {
                        let folders_str: String = r.get(1)?;
                        let list = folders_str.split('+').map(str::to_string).collect();
                        Ok((r.get(0)?, list, r.get(2)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .expect("local folders");
        assert_eq!(
            local_folders,
            vec![
                (
                    "m-inbox".to_string(),
                    vec![expected_parent_folder.to_string()],
                    false
                ),
                ("m-spam".to_string(), vec!["fld-junk".to_string()], false),
            ],
            "spam reply must stay only in fld-junk (use_trash={use_trash})"
        );

        let inbox_after = store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Inbox),
                Some(account.id),
                20,
                None,
            )
            .expect("inbox after")
            .items;
        let junk_after = store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Spam),
                Some(account.id),
                20,
                None,
            )
            .expect("junk after")
            .items;
        let target_after = store
            .list_folder_threads(expected_parent_scope, Some(account.id), 20, None)
            .expect("target after")
            .items;

        assert!(inbox_after.is_empty());
        assert_eq!(junk_after.len(), 1);
        assert_eq!(junk_after[0].message_count, 1);
        assert_eq!(target_after.len(), 1);
        assert_eq!(target_after[0].message_count, 1);
        assert_ne!(junk_after[0].id, target_after[0].id);

        handle.shutdown().await.expect("shutdown");
        let _ = join.await;
    }
}

#[tokio::test]
async fn graph_mail_sync_classifies_cid_attachments_vs_referenced_inline_images() {
    let server = MockServer::start().await;
    let (_dir, store) = open_test_store();
    let account = microsoft_account("me@contoso.com", "Me", None);
    store.upsert_account(&account).expect("upsert account");

    Mock::given(method("GET"))
        .and(path("/me/mailFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {
                    "id": "fld-inbox",
                    "displayName": "Inbox",
                    "wellKnownName": "inbox",
                    "childFolderCount": 0,
                    "totalItemCount": 1
                }
            ]
        })))
        .mount(&server)
        .await;

    for well_known in [
        "sentitems",
        "drafts",
        "deleteditems",
        "junkemail",
        "archive",
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/me/mailFolders/{well_known}")))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
    }

    Mock::given(method("GET"))
        .and(path("/me/mailFolders/fld-inbox/messages/delta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {
                    "id": "msg-xltx",
                    "conversationId": "conv-xltx",
                    "internetMessageId": "<graph-xltx@contoso.com>",
                    "subject": "[Archive/Files] 팁스 과제 구입품 라벨_A4 6칸.xltx",
                    "from": { "emailAddress": { "name": "Sender", "address": "sender@contoso.com" } },
                    "toRecipients": [{ "emailAddress": { "name": "Me", "address": "me@contoso.com" } }],
                    "parentFolderId": "fld-inbox",
                    "receivedDateTime": "2026-12-29T09:00:00Z",
                    "sentDateTime": "2026-12-29T09:00:00Z",
                    "bodyPreview": "Attached template",
                    "isRead": false,
                    "isDraft": false,
                    "hasAttachments": true
                }
            ],
            "@odata.deltaLink": format!("{}/me/mailFolders/fld-inbox/messages/delta?deltatoken=d1", server.uri())
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/me/messages/msg-xltx"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg-xltx",
            "conversationId": "conv-xltx",
            "internetMessageId": "<graph-xltx@contoso.com>",
            "subject": "[Archive/Files] 팁스 과제 구입품 라벨_A4 6칸.xltx",
            "from": { "emailAddress": { "name": "Sender", "address": "sender@contoso.com" } },
            "toRecipients": [{ "emailAddress": { "name": "Me", "address": "me@contoso.com" } }],
            "parentFolderId": "fld-inbox",
            "receivedDateTime": "2026-12-29T09:00:00Z",
            "sentDateTime": "2026-12-29T09:00:00Z",
            "bodyPreview": "Attached template",
            "body": {
                "contentType": "html",
                "content": "<p>Attached template</p><img src=\"cid:logo123\">"
            },
            "isRead": false,
            "isDraft": false,
            "hasAttachments": true,
            "attachments": [
                {
                    "id": "att-xltx",
                    "name": "팁스 과제 구입품 라벨_A4 6칸.xltx",
                    "contentType": "application/vnd.openxmlformats-officedocument.spreadsheetml.template",
                    "size": 14320,
                    "isInline": true,
                    "contentId": "f_my6zbqbu0"
                },
                {
                    "id": "att-logo",
                    "name": "logo.png",
                    "contentType": "image/png",
                    "size": 512,
                    "isInline": true,
                    "contentId": "logo123"
                },
                {
                    "id": "att-photo",
                    "name": "photo.jpg",
                    "contentType": "image/jpeg",
                    "size": 8192,
                    "isInline": true,
                    "contentId": "f_photo1"
                }
            ]
        })))
        .mount(&server)
        .await;

    let driver = MicrosoftGraphMailDriver::new(
        MicrosoftGraphMailConfig::new(
            &account.primary_email,
            Arc::new(StaticTokenProvider("tok".to_string())),
        )
        .with_base_url(server.uri()),
    )
    .expect("graph driver");
    let (dirty_tx, dirty_rx) = async_channel::bounded(64);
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
            background_ac_poll_interval: Duration::from_secs(120),
            battery_poll_interval: Duration::from_secs(300),
            outbox_batch_delay: Duration::from_millis(5),
            ..CoordinatorConfig::default()
        },
    );

    handle.sync_now().await.expect("sync now");
    wait_for_idle(&dirty_rx).await;

    let threads = store
        .list_threads(&ThreadListQuery {
            account_id: Some(account.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 10,
            cursor: None,
        })
        .expect("list threads");
    assert_eq!(threads.items.len(), 1);
    assert!(threads.items[0].has_attachments);

    let detail = store
        .get_thread_detail(threads.items[0].id)
        .expect("detail")
        .expect("exists");
    let xltx = detail
        .attachments
        .iter()
        .find(|a| a.filename == "팁스 과제 구입품 라벨_A4 6칸.xltx")
        .expect("xltx");
    assert!(!xltx.is_inline);

    let logo = detail
        .attachments
        .iter()
        .find(|a| a.filename == "logo.png")
        .expect("logo");
    assert!(logo.is_inline);

    let photo = detail
        .attachments
        .iter()
        .find(|a| a.filename == "photo.jpg")
        .expect("photo");
    assert!(!photo.is_inline);

    handle.shutdown().await.expect("shutdown");
    let _ = join.await;
}

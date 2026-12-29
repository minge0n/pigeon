use std::collections::HashMap;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{Duration as ChronoDuration, Utc};
use pigeon_connector::caldav::CalDavConfig;
use pigeon_connector::caldav::client::{CalDavError, CalDavTransport};
use pigeon_connector::driver::ConnectorError;
use pigeon_connector::google_cal_oauth::{
    BearerTokenProvider, GOOGLE_CALENDAR_OAUTH_SCOPE, GOOGLE_GMAIL_MODIFY_SCOPE,
    GOOGLE_GMAIL_SEND_SCOPE, GOOGLE_GMAIL_SETTINGS_BASIC_SCOPE, GOOGLE_MAIL_OAUTH_SCOPE,
    GoogleOAuthClientConfig, GoogleOAuthScopes, GoogleOAuthTokenSource, fetch_google_userinfo_from,
    google_caldav_v2_principal_url, pkce_s256_challenge, resolve_google_oauth_client_with_dotenv,
    resolve_google_oauth_client_with_dotenv_paths, start_loopback_flow,
    start_loopback_flow_with_scopes, validate_granted_scopes,
};
use pigeon_connector::imap_smtp::{ImapAuth, ImapSmtpConfig, send_raw_smtp};
use pigeon_connector::{
    AccountConnection, ProbeTimeouts, verify_google_caldav_oauth,
    verify_imap_smtp_caldav_connection,
};
use pigeon_core::model::AccountId;
use pigeon_store::{
    CalDavOAuthCredentials, CredentialVault, MemoryCredentialVault, caldav_oauth_key,
    caldav_password_key, imap_password_key, smtp_password_key,
};
use rcgen::{CertificateParams, KeyPair};
use rustls::pki_types::PrivateKeyDer;
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use url::Url;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

fn parse_form_body(req: &Request) -> HashMap<String, String> {
    url::form_urlencoded::parse(&req.body)
        .into_owned()
        .collect()
}

struct PkceTokenResponder {
    expected_client_id: String,
    expected_client_secret: String,
    expected_code: String,
    expected_redirect_uri: String,
    expected_challenge: String,
}

impl Respond for PkceTokenResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let form = parse_form_body(request);
        assert_eq!(
            form.get("grant_type").map(String::as_str),
            Some("authorization_code")
        );
        assert_eq!(
            form.get("client_id").map(String::as_str),
            Some(self.expected_client_id.as_str())
        );
        assert_eq!(
            form.get("client_secret").map(String::as_str),
            Some(self.expected_client_secret.as_str())
        );
        assert_eq!(
            form.get("code").map(String::as_str),
            Some(self.expected_code.as_str())
        );
        assert_eq!(
            form.get("redirect_uri").map(String::as_str),
            Some(self.expected_redirect_uri.as_str())
        );

        let verifier = form
            .get("code_verifier")
            .expect("code_verifier must be sent to /token");
        assert!(verifier.len() >= 43);
        assert_eq!(pkce_s256_challenge(verifier), self.expected_challenge);

        ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "ya29.initial-access-token",
            "expires_in": 3600,
            "refresh_token": "1//refresh-token-abc",
            "scope": GOOGLE_CALENDAR_OAUTH_SCOPE,
            "token_type": "Bearer"
        }))
    }
}

#[tokio::test]
async fn loopback_pkce_s256_handshake_ignores_favicon_rejects_bad_state_and_exchanges_code() {
    let token_server = MockServer::start().await;
    let config = GoogleOAuthClientConfig {
        client_id: "test-google-desktop-client-id".to_string(),
        client_secret: Some("desktop-client-secret".to_string()),
        auth_endpoint: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
        token_endpoint: format!("{}/token", token_server.uri()),
    };

    let (authorize_url, pending) = start_loopback_flow(config, Some("alice@gmail.com"))
        .await
        .expect("start loopback flow");
    let redirect_uri = pending.redirect_uri().to_string();

    let parsed_auth = Url::parse(&authorize_url).expect("parse authorize URL");
    let params: HashMap<String, String> = parsed_auth.query_pairs().into_owned().collect();
    assert_eq!(
        params.get("scope").map(String::as_str),
        Some(GoogleOAuthScopes::CalendarOnly.as_scope_param())
    );
    assert_eq!(
        params.get("response_type").map(String::as_str),
        Some("code")
    );
    assert_eq!(
        params.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    assert_eq!(
        params.get("access_type").map(String::as_str),
        Some("offline")
    );
    assert_eq!(params.get("prompt").map(String::as_str), Some("consent"));
    assert_eq!(
        params.get("include_granted_scopes").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        params.get("login_hint").map(String::as_str),
        Some("alice@gmail.com")
    );
    assert_eq!(
        params.get("redirect_uri").map(String::as_str),
        Some(redirect_uri.as_str())
    );

    let state = params.get("state").expect("state param").clone();
    let code_challenge = params
        .get("code_challenge")
        .expect("code_challenge param")
        .clone();

    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(PkceTokenResponder {
            expected_client_id: "test-google-desktop-client-id".to_string(),
            expected_client_secret: "desktop-client-secret".to_string(),
            expected_code: "auth-code-123".to_string(),
            expected_redirect_uri: redirect_uri.clone(),
            expected_challenge: code_challenge,
        })
        .expect(1)
        .mount(&token_server)
        .await;

    let cancel = CancellationToken::new();
    let flow_task = tokio::spawn(async move {
        pending
            .wait_and_exchange(cancel, Duration::from_secs(10))
            .await
    });

    let http = reqwest::Client::new();
    let base_callback = Url::parse(&redirect_uri).expect("parse redirect_uri");
    let origin = format!(
        "http://{}:{}",
        base_callback.host_str().expect("host"),
        base_callback.port().expect("port")
    );

    let favicon_resp = http
        .get(format!("{origin}/favicon.ico"))
        .send()
        .await
        .expect("favicon request");
    assert_eq!(favicon_resp.status(), 404);

    let bad_state_resp = http
        .get(format!(
            "{redirect_uri}?code=spoofed-code&state=wrong-state-token"
        ))
        .send()
        .await
        .expect("bad state request");
    assert_eq!(bad_state_resp.status(), 400);

    let valid_resp = http
        .get(format!("{redirect_uri}?code=auth-code-123&state={state}"))
        .send()
        .await
        .expect("valid callback request");
    assert_eq!(valid_resp.status(), 200);
    let html = valid_resp.text().await.expect("callback HTML body");
    assert!(html.contains("Signed in to Google"));
    assert!(!html.contains("<script"));
    assert!(!html.contains("http://"));
    assert!(!html.contains("https://"));

    let tokens = flow_task
        .await
        .expect("flow task join")
        .expect("token exchange succeeds");
    assert_eq!(tokens.refresh_token.as_str(), "1//refresh-token-abc");
    assert_eq!(tokens.access_token.as_str(), "ya29.initial-access-token");
    assert!(tokens.expires_at > Utc::now() + ChronoDuration::minutes(50));
}

#[tokio::test]
async fn loopback_flow_handles_cancellation_and_access_denied() {
    let config = GoogleOAuthClientConfig::new("client-id", None);

    let (_, pending_cancel) = start_loopback_flow(config.clone(), None)
        .await
        .expect("start flow for cancel");
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let cancel_task = tokio::spawn(async move {
        pending_cancel
            .wait_and_exchange(cancel, Duration::from_secs(10))
            .await
    });
    cancel_trigger.cancel();
    let cancel_err = cancel_task
        .await
        .expect("join cancel task")
        .expect_err("cancelled flow must error");
    assert!(matches!(cancel_err, ConnectorError::Permanent(_)));

    let (authorize_url, pending_denied) = start_loopback_flow(config, None)
        .await
        .expect("start flow for access_denied");
    let state = Url::parse(&authorize_url)
        .expect("parse authorize url")
        .query_pairs()
        .find_map(|(k, v)| (k == "state").then(|| v.into_owned()))
        .expect("state param");
    let redirect_uri = pending_denied.redirect_uri().to_string();
    let denied_task = tokio::spawn(async move {
        pending_denied
            .wait_and_exchange(CancellationToken::new(), Duration::from_secs(10))
            .await
    });

    let spoofed = reqwest::Client::new()
        .get(format!(
            "{redirect_uri}?error=access_denied&error_description=Forged"
        ))
        .send()
        .await
        .expect("send forged access_denied callback without state");
    assert_eq!(spoofed.status(), 400);

    let resp = reqwest::Client::new()
        .get(format!(
            "{redirect_uri}?error=access_denied&error_description=User+declined&state={state}"
        ))
        .send()
        .await
        .expect("send access_denied callback with matching state");
    assert_eq!(resp.status(), 200);

    let denied_err = denied_task
        .await
        .expect("join denied task")
        .expect_err("access_denied must error");
    assert!(denied_err.is_auth_revoked());
}

fn google_principal_xml(principal_href: &str, home_href: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:response>
    <d:href>{principal_href}</d:href>
    <d:propstat>
      <d:prop>
        <d:current-user-principal><d:href>{principal_href}</d:href></d:current-user-principal>
        <c:calendar-home-set><d:href>{home_href}</d:href></c:calendar-home-set>
        <c:calendar-user-address-set><d:href>mailto:alice@gmail.com</d:href></c:calendar-user-address-set>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#
    )
}

fn google_calendars_xml(calendar_href: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:a="http://apple.com/ns/ical/">
  <d:response>
    <d:href>{calendar_href}</d:href>
    <d:propstat>
      <d:prop>
        <d:resourcetype><d:collection/><c:calendar/></d:resourcetype>
        <d:displayname>Alice Primary</d:displayname>
        <a:calendar-color>#039BE5</a:calendar-color>
        <c:supported-calendar-component-set><c:comp name="VEVENT"/></c:supported-calendar-component-set>
        <d:current-user-privilege-set><d:privilege><d:write/></d:privilege></d:current-user-privilege-set>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#
    )
}

#[tokio::test]
async fn google_caldav_v2_discover_succeeds_when_well_known_returns_401_and_verify_passes() {
    assert_eq!(
        google_caldav_v2_principal_url("alice+work@gmail.com"),
        "https://apidata.googleusercontent.com/caldav/v2/alice%2Bwork%40gmail.com/user"
    );

    let server = MockServer::start().await;
    let encoded_principal_path = "/caldav/v2/alice%40gmail.com/user";
    let decoded_principal_path = "/caldav/v2/alice@gmail.com/user";
    let encoded_home_path = "/caldav/v2/alice%40gmail.com/events/";
    let decoded_home_path = "/caldav/v2/alice@gmail.com/events/";
    let cal_path = "/caldav/v2/alice%40gmail.com/events/primary/";

    Mock::given(method("GET"))
        .and(path("/.well-known/caldav"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;

    for principal in [encoded_principal_path, decoded_principal_path] {
        Mock::given(method("PROPFIND"))
            .and(path(principal))
            .and(header("authorization", "Bearer valid-google-token"))
            .respond_with(
                ResponseTemplate::new(207)
                    .insert_header("content-type", "application/xml; charset=utf-8")
                    .set_body_string(google_principal_xml(
                        encoded_principal_path,
                        encoded_home_path,
                    )),
            )
            .mount(&server)
            .await;
    }

    for home in [encoded_home_path, decoded_home_path] {
        Mock::given(method("PROPFIND"))
            .and(path(home))
            .and(header("authorization", "Bearer valid-google-token"))
            .respond_with(
                ResponseTemplate::new(207)
                    .insert_header("content-type", "application/xml; charset=utf-8")
                    .set_body_string(google_calendars_xml(cal_path)),
            )
            .mount(&server)
            .await;

        Mock::given(method("OPTIONS"))
            .and(path(home))
            .and(header("authorization", "Bearer valid-google-token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("DAV", "1, 2, calendar-access, calendar-auto-schedule"),
            )
            .mount(&server)
            .await;
    }

    let google_config = CalDavConfig::bearer(
        format!("{}{}", server.uri(), encoded_principal_path),
        "valid-google-token",
    )
    .with_insecure_http(true);

    let mut transport = CalDavTransport::new(&google_config).expect("build transport");
    let info = transport
        .discover()
        .await
        .expect("discover must ignore 401 on /.well-known/caldav for explicit path");
    assert_eq!(info.principal_href, decoded_principal_path);
    assert_eq!(info.calendar_home_set_href, decoded_home_path);
    assert!(info.supports_calendar_auto_schedule);

    let calendar_count = verify_google_caldav_oauth(&google_config, ProbeTimeouts::default())
        .await
        .expect("verify_google_caldav_oauth succeeds");
    assert_eq!(calendar_count, 1);

    let root_config = CalDavConfig::bearer(format!("{}/", server.uri()), "valid-google-token")
        .with_insecure_http(true);
    let mut root_transport = CalDavTransport::new(&root_config).expect("build root transport");
    let root_err = root_transport
        .discover()
        .await
        .expect_err("root base_url must still surface 401 from /.well-known/caldav");
    assert!(matches!(
        root_err,
        CalDavError::Status(http::StatusCode::UNAUTHORIZED)
    ));
}

#[tokio::test]
async fn dynamic_bearer_auto_refreshes_single_flight_retries_401_and_maps_invalid_grant() {
    let token_server = MockServer::start().await;
    let caldav_server = MockServer::start().await;
    let refresh_hits = Arc::new(AtomicUsize::new(0));
    let refresh_hits_clone = Arc::clone(&refresh_hits);

    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(move |req: &Request| {
            let form = parse_form_body(req);
            assert_eq!(
                form.get("grant_type").map(String::as_str),
                Some("refresh_token")
            );
            assert_eq!(
                form.get("refresh_token").map(String::as_str),
                Some("1//stored-refresh-token")
            );
            assert_eq!(
                form.get("client_secret").map(String::as_str),
                Some("desktop-secret")
            );
            let hit = refresh_hits_clone.fetch_add(1, Ordering::SeqCst) + 1;
            ResponseTemplate::new(200).set_body_json(json!({
                "access_token": format!("ya29.refreshed-{hit}"),
                "expires_in": 3600,
                "token_type": "Bearer"
            }))
        })
        .mount(&token_server)
        .await;

    let oauth_config = GoogleOAuthClientConfig {
        client_id: "desktop-client-id".to_string(),
        client_secret: Some("desktop-secret".to_string()),
        auth_endpoint: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
        token_endpoint: format!("{}/token", token_server.uri()),
    };

    // Single-flight deduplication when 5 callers hit an expired token concurrently.
    let expired_source = Arc::new(
        GoogleOAuthTokenSource::new(
            oauth_config.clone(),
            "1//stored-refresh-token",
            Some("ya29.expired".to_string()),
            Some(Utc::now() - ChronoDuration::seconds(10)),
        )
        .expect("token source"),
    );

    let mut handles = Vec::new();
    for _ in 0..5 {
        let source = Arc::clone(&expired_source);
        handles.push(tokio::spawn(async move { source.bearer_token().await }));
    }
    for handle in handles {
        let token = handle.await.expect("join").expect("token");
        assert_eq!(token.as_str(), "ya29.refreshed-1");
    }
    assert_eq!(refresh_hits.load(Ordering::SeqCst), 1);

    // Cached token triggers 401 on CalDAV -> invalidate_and_refresh -> retry succeeds with 207.
    let home_path = "/caldav/v2/alice%40gmail.com/events/";
    let cal_path = "/caldav/v2/alice%40gmail.com/events/primary/";
    Mock::given(method("PROPFIND"))
        .and(path(home_path))
        .and(header("authorization", "Bearer ya29.stale-but-unexpired"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&caldav_server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path(home_path))
        .and(header("authorization", "Bearer ya29.refreshed-2"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("content-type", "application/xml; charset=utf-8")
                .set_body_string(google_calendars_xml(cal_path)),
        )
        .expect(1)
        .mount(&caldav_server)
        .await;

    let retry_source = Arc::new(
        GoogleOAuthTokenSource::new(
            oauth_config,
            "1//stored-refresh-token",
            Some("ya29.stale-but-unexpired".to_string()),
            Some(Utc::now() + ChronoDuration::minutes(30)),
        )
        .expect("retry token source"),
    );
    let config = CalDavConfig::dynamic_bearer(
        format!("{}{}", caldav_server.uri(), home_path),
        retry_source,
    )
    .with_insecure_http(true);
    let transport = CalDavTransport::new(&config).expect("build dynamic transport");
    let calendars = transport
        .find_calendars(home_path)
        .await
        .expect("401 must trigger refresh and retry");
    assert_eq!(calendars.len(), 1);
    assert_eq!(
        calendars[0].collection.href,
        "/caldav/v2/alice@gmail.com/events/primary/"
    );

    // invalid_grant maps to ConnectorError::AuthRevoked.
    let revoked_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": "invalid_grant",
            "error_description": "Token has been expired or revoked."
        })))
        .expect(1)
        .mount(&revoked_server)
        .await;

    let revoked_source = GoogleOAuthTokenSource::new(
        GoogleOAuthClientConfig {
            client_id: "desktop-client-id".to_string(),
            client_secret: None,
            auth_endpoint: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
            token_endpoint: format!("{}/token", revoked_server.uri()),
        },
        "1//revoked-refresh-token",
        None,
        None,
    )
    .expect("revoked token source");

    let err = revoked_source
        .invalidate_and_refresh()
        .await
        .expect_err("invalid_grant must fail");
    assert!(err.is_auth_revoked());
}

#[test]
fn credential_vault_persists_redacts_and_cleans_up_caldav_oauth_credentials() {
    let vault = MemoryCredentialVault::new();
    let account_id = AccountId::new_v7();
    let creds = CalDavOAuthCredentials {
        client_id: "test-google-desktop-client-id".to_string(),
        client_secret: Some("super-secret-client".to_string()),
        refresh_token: "1//super-secret-refresh".to_string(),
        access_token: Some("ya29.super-secret-access".to_string()),
        expires_at: Some(Utc::now() + ChronoDuration::minutes(30)),
        mail_xoauth2: false,
    };

    let debug_text = format!("{creds:?}");
    assert!(!debug_text.contains("super-secret-client"));
    assert!(!debug_text.contains("super-secret-refresh"));
    assert!(!debug_text.contains("super-secret-access"));

    vault
        .set_caldav_oauth(account_id, &creds)
        .expect("store oauth creds");
    assert_eq!(
        caldav_oauth_key(account_id),
        format!("{account_id}:caldav-oauth")
    );
    assert!(
        vault
            .get_secret(&caldav_oauth_key(account_id))
            .expect("raw secret lookup")
            .is_some()
    );
    assert_eq!(
        vault
            .get_caldav_oauth(account_id)
            .expect("load oauth creds"),
        Some(creds.clone())
    );

    // Deleting by bare account_id also cleans up <account_id>:caldav-oauth.
    vault
        .delete_secret(&account_id.to_string())
        .expect("delete by account_id");
    assert_eq!(
        vault
            .get_caldav_oauth(account_id)
            .expect("after bare delete"),
        None
    );

    // delete_account_credentials cleans up all mail + calendar credentials for an account.
    vault
        .set_password(&imap_password_key(account_id), "imap-pw")
        .expect("set imap");
    vault
        .set_password(&smtp_password_key(account_id), "smtp-pw")
        .expect("set smtp");
    vault
        .set_password(&caldav_password_key(account_id), "caldav-pw")
        .expect("set caldav");
    vault
        .set_caldav_oauth(account_id, &creds)
        .expect("re-store oauth");

    vault
        .delete_account_credentials(account_id)
        .expect("delete_account_credentials");
    assert!(
        vault
            .get_password(&imap_password_key(account_id))
            .expect("imap")
            .is_none()
    );
    assert!(
        vault
            .get_password(&smtp_password_key(account_id))
            .expect("smtp")
            .is_none()
    );
    assert!(
        vault
            .get_password(&caldav_password_key(account_id))
            .expect("caldav")
            .is_none()
    );
    assert!(vault.get_caldav_oauth(account_id).expect("oauth").is_none());
}

#[test]
fn oauth_client_resolution_precedence_and_unconfigured_none() {
    let dir = TempDir::new().expect("tempdir");
    let dotenv_path = dir.path().join(".env");

    // Unconfigured returns None cleanly (unless process env or compile-time env sets it).
    if std::env::var_os("PIGEON_GOOGLE_CLIENT_ID").is_none()
        && std::env::var_os("PIGEON_GOOGLE_CALENDAR_CLIENT_ID").is_none()
        && option_env!("PIGEON_GOOGLE_CLIENT_ID").is_none()
        && option_env!("PIGEON_GOOGLE_CALENDAR_CLIENT_ID").is_none()
    {
        assert!(resolve_google_oauth_client_with_dotenv(None, &dotenv_path).is_none());
    }

    if std::env::var_os("PIGEON_GOOGLE_CLIENT_ID").is_none()
        && std::env::var_os("PIGEON_GOOGLE_CALENDAR_CLIENT_ID").is_none()
    {
        // Legacy calendar-only .env key still works as fallback.
        fs::write(
            &dotenv_path,
            "PIGEON_GOOGLE_CALENDAR_CLIENT_ID=\"cal-dotenv-id\"\nPIGEON_GOOGLE_CALENDAR_CLIENT_SECRET=cal-dotenv-secret\n",
        )
        .expect("write legacy .env");
        let from_legacy =
            resolve_google_oauth_client_with_dotenv(None, &dotenv_path).expect("resolve legacy");
        assert_eq!(from_legacy.client_id, "cal-dotenv-id");
        assert_eq!(
            from_legacy.client_secret.as_deref(),
            Some("cal-dotenv-secret")
        );

        // Unified PIGEON_GOOGLE_CLIENT_ID takes precedence over legacy PIGEON_GOOGLE_CALENDAR_CLIENT_ID.
        fs::write(
            &dotenv_path,
            "PIGEON_GOOGLE_CLIENT_ID=\"unified-dotenv-id\"\nPIGEON_GOOGLE_CLIENT_SECRET=unified-dotenv-secret\nPIGEON_GOOGLE_CALENDAR_CLIENT_ID=\"cal-dotenv-id\"\n",
        )
        .expect("write unified .env");
        let from_unified =
            resolve_google_oauth_client_with_dotenv(None, &dotenv_path).expect("resolve unified");
        assert_eq!(from_unified.client_id, "unified-dotenv-id");
        assert_eq!(
            from_unified.client_secret.as_deref(),
            Some("unified-dotenv-secret")
        );
    }

    // Explicit caller override takes highest precedence.
    let override_cfg =
        GoogleOAuthClientConfig::new("override-client-id", Some("override-secret".to_string()));
    let resolved = resolve_google_oauth_client_with_dotenv(Some(override_cfg), &dotenv_path)
        .expect("resolve override");
    assert_eq!(resolved.client_id, "override-client-id");
    assert_eq!(resolved.client_secret.as_deref(), Some("override-secret"));
}

#[test]
fn google_and_microsoft_oauth_resolve_from_data_dir_dotenv_paths() {
    if std::env::var_os("PIGEON_GOOGLE_CLIENT_ID").is_some()
        || std::env::var_os("PIGEON_GOOGLE_CALENDAR_CLIENT_ID").is_some()
        || std::env::var_os("PIGEON_MICROSOFT_CLIENT_ID").is_some()
    {
        return;
    }

    let dir = TempDir::new().expect("tempdir");
    let fake_home = dir.path().join("home");
    let data_dir = pigeon_core::app_identity::locate_data_dir(
        &fake_home,
        pigeon_core::app_identity::ACTIVE_BUNDLE_ID,
    );
    fs::create_dir_all(&data_dir).expect("mkdir data dir");
    fs::write(
        data_dir.join(".env"),
        "PIGEON_GOOGLE_CLIENT_ID=\"g-data-dir-id\"\n\
         PIGEON_GOOGLE_CLIENT_SECRET=\"g-sec\\\"ret\"\n\
         PIGEON_MICROSOFT_CLIENT_ID=\"ms-data-dir-id\"\n\
         PIGEON_MICROSOFT_CLIENT_SECRET=\"ms-sec\\\\ret\"\n",
    )
    .expect("write data_dir .env");

    let absent_cwd_dotenv = dir.path().join("absent-cwd.env");
    let paths = pigeon_core::dotenv::default_dotenv_paths_for(&absent_cwd_dotenv, |key| {
        if key == "HOME" {
            Some(fake_home.to_string_lossy().into_owned())
        } else {
            None
        }
    });

    let google = resolve_google_oauth_client_with_dotenv_paths(None, &paths)
        .expect("google oauth resolves from data_dir .env");
    assert_eq!(google.client_id, "g-data-dir-id");
    assert_eq!(google.client_secret.as_deref(), Some("g-sec\"ret"));

    let microsoft =
        pigeon_connector::microsoft_graph::resolve_microsoft_oauth_client_with_dotenv_paths(
            None, &paths,
        )
        .expect("microsoft oauth resolves from data_dir .env");
    assert_eq!(microsoft.client_id, "ms-data-dir-id");
    assert_eq!(microsoft.client_secret.as_deref(), Some(r"ms-sec\ret"));
}

#[tokio::test]
async fn mail_and_calendar_scope_and_userinfo_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "ya29.valid",
            "expires_in": 3600,
            "refresh_token": "1//mail-and-cal-refresh",
            "token_type": "Bearer"
        })))
        .mount(&server)
        .await;

    let mut config = GoogleOAuthClientConfig::new(
        "test-google-desktop-client-id",
        Some("test-secret".to_string()),
    );
    config.token_endpoint = format!("{}/token", server.uri());
    let (authorize_url, pending) = start_loopback_flow_with_scopes(
        config,
        Some("ada@example.com"),
        GoogleOAuthScopes::MailAndCalendar,
    )
    .await
    .expect("start mail+calendar loopback flow");

    let parsed = Url::parse(&authorize_url).expect("parse authorize url");
    let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
    let scope = params.get("scope").expect("scope param");
    assert!(scope.contains(GOOGLE_GMAIL_MODIFY_SCOPE));
    assert!(scope.contains(GOOGLE_GMAIL_SEND_SCOPE));
    assert!(scope.contains(GOOGLE_GMAIL_SETTINGS_BASIC_SCOPE));
    assert!(scope.contains(GOOGLE_MAIL_OAUTH_SCOPE));
    assert!(scope.contains(GOOGLE_CALENDAR_OAUTH_SCOPE));
    assert!(scope.contains("openid"));
    assert!(scope.contains("email"));
    assert!(scope.contains("profile"));

    let redirect_uri = pending.redirect_uri().to_string();
    let state = params.get("state").expect("state param").clone();
    let cancel = CancellationToken::new();
    let flow_task = tokio::spawn(pending.wait_and_exchange(cancel, Duration::from_secs(5)));

    let callback_resp = reqwest::Client::new()
        .get(format!("{redirect_uri}?code=mail-cal-code&state={state}"))
        .send()
        .await
        .expect("callback request");
    assert_eq!(callback_resp.status(), 200);
    let html = callback_resp.text().await.expect("callback HTML body");
    assert!(html.contains("Signed in to Google"));
    let tokens = flow_task
        .await
        .expect("flow task join")
        .expect("token exchange succeeds");
    assert_eq!(tokens.access_token.as_str(), "ya29.valid");

    Mock::given(method("GET"))
        .and(path("/v1/userinfo"))
        .and(header("authorization", "Bearer ya29.valid"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "email": "ada@example.com",
            "name": "Ada Lovelace"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/userinfo"))
        .and(header("authorization", "Bearer ya29.revoked"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;

    let info = fetch_google_userinfo_from(&format!("{}/v1/userinfo", server.uri()), "ya29.valid")
        .await
        .expect("fetch userinfo");
    assert_eq!(info.email, "ada@example.com");
    assert_eq!(info.display_name.as_deref(), Some("Ada Lovelace"));

    let err = fetch_google_userinfo_from(&format!("{}/v1/userinfo", server.uri()), "ya29.revoked")
        .await
        .expect_err("401 must fail");
    assert!(matches!(err, ConnectorError::AuthRevoked(_)), "got: {err}");
}

fn generate_localhost_tls() -> (TlsAcceptor, Vec<u8>) {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut ca_params = CertificateParams::new(Vec::new()).expect("CA params");
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Google OAuth test CA");
    let ca_key = KeyPair::generate().expect("CA key");
    let ca_cert = ca_params.self_signed(&ca_key).expect("CA cert");
    let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

    let mut server_params =
        CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .expect("server cert params");
    server_params.is_ca = rcgen::IsCa::NoCa;
    server_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let today = Utc::now().date_naive();
    let day = |date: chrono::NaiveDate| {
        use chrono::Datelike;
        rcgen::date_time_ymd(date.year(), date.month() as u8, date.day() as u8)
    };
    server_params.not_before = day(today - chrono::Days::new(2));
    server_params.not_after = day(today + chrono::Days::new(300));
    let server_key = KeyPair::generate().expect("server key");
    let server_cert = server_params
        .signed_by(&server_key, &issuer)
        .expect("server cert");

    let key_der = PrivateKeyDer::Pkcs8(server_key.serialize_der().into());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_no_client_auth()
        .with_single_cert(vec![server_cert.der().clone()], key_der)
        .expect("tls server config");
    (
        TlsAcceptor::from(Arc::new(server_cfg)),
        ca_cert.der().to_vec(),
    )
}

async fn spawn_xoauth2_imap_server(
    acceptor: TlsAcceptor,
    accepted_token: &'static str,
    accepted_password: &'static str,
) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind imap");
    let port = listener.local_addr().expect("local_addr").port();
    let empty_error_acks = Arc::new(AtomicUsize::new(0));
    let acks_clone = Arc::clone(&empty_error_acks);

    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let acks = Arc::clone(&acks_clone);
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let (read_half, mut write_half) = tokio::io::split(tls);
                let mut reader = BufReader::new(read_half);
                let _ = write_half
                    .write_all(
                        b"* OK [CAPABILITY IMAP4rev1 AUTH=XOAUTH2 SASL-IR] Mock Gmail IMAP ready\r\n",
                    )
                    .await;
                let mut line = String::new();
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    let mut parts = trimmed.splitn(3, ' ');
                    let Some(tag) = parts.next() else {
                        continue;
                    };
                    let cmd = parts.next().unwrap_or("").to_ascii_uppercase();
                    let rest = parts.next().unwrap_or("");
                    match cmd.as_str() {
                        "CAPABILITY" => {
                            let _ = write_half
                                .write_all(
                                    format!(
                                        "* CAPABILITY IMAP4rev1 AUTH=XOAUTH2 SASL-IR\r\n{tag} OK CAPABILITY completed\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        }
                        "AUTHENTICATE" => {
                            let b64 = rest.split_whitespace().nth(1).unwrap_or("");
                            let decoded = BASE64_STANDARD
                                .decode(b64)
                                .ok()
                                .and_then(|bytes| String::from_utf8(bytes).ok())
                                .unwrap_or_default();
                            if decoded.contains(&format!("auth=Bearer {accepted_token}")) {
                                let _ = write_half
                                    .write_all(
                                        format!("{tag} OK AUTHENTICATE completed\r\n").as_bytes(),
                                    )
                                    .await;
                            } else {
                                // Simulate Google's base64 JSON error continuation challenge.
                                let _ = write_half
                                    .write_all(
                                        b"+ eyJzdGF0dXMiOiI0MDAiLCJzY2hlbWVzIjoiQmVhcmVyIn0=\r\n",
                                    )
                                    .await;
                                let mut ack = String::new();
                                if reader.read_line(&mut ack).await.is_ok() && ack.trim().is_empty()
                                {
                                    acks.fetch_add(1, Ordering::SeqCst);
                                }
                                let _ = write_half
                                    .write_all(
                                        format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n")
                                            .as_bytes(),
                                    )
                                    .await;
                            }
                        }
                        "LOGIN" => {
                            if rest.contains(accepted_password) {
                                let _ = write_half
                                    .write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                                    .await;
                            } else {
                                let _ = write_half
                                    .write_all(
                                        format!("{tag} NO [AUTHENTICATIONFAILED] Bad password\r\n")
                                            .as_bytes(),
                                    )
                                    .await;
                            }
                        }
                        "LIST" => {
                            let _ = write_half
                                .write_all(
                                    format!(
                                        "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK LIST completed\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        }
                        "LOGOUT" => {
                            let _ = write_half
                                .write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes())
                                .await;
                            break;
                        }
                        _ => {
                            let _ = write_half
                                .write_all(format!("{tag} OK\r\n").as_bytes())
                                .await;
                        }
                    }
                }
            });
        }
    });

    (port, empty_error_acks)
}

async fn spawn_xoauth2_smtp_server(
    acceptor: TlsAcceptor,
    accepted_token: &'static str,
    accepted_password: &'static str,
) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind smtp");
    let port = listener.local_addr().expect("local_addr").port();
    let delivered = Arc::new(AtomicUsize::new(0));
    let delivered_clone = Arc::clone(&delivered);

    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let delivered = Arc::clone(&delivered_clone);
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let (read_half, mut write_half) = tokio::io::split(tls);
                let mut reader = BufReader::new(read_half);
                let _ = write_half
                    .write_all(b"220 localhost ESMTP Mock Gmail SMTP\r\n")
                    .await;
                let mut line = String::new();
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    let upper = trimmed.to_ascii_uppercase();
                    if upper.starts_with("EHLO") || upper.starts_with("HELO") {
                        let _ = write_half
                            .write_all(
                                b"250-localhost\r\n250-AUTH XOAUTH2 PLAIN LOGIN\r\n250 OK\r\n",
                            )
                            .await;
                    } else if upper.starts_with("AUTH XOAUTH2") {
                        let b64 = trimmed.split_whitespace().nth(2).unwrap_or("");
                        let decoded = BASE64_STANDARD
                            .decode(b64)
                            .ok()
                            .and_then(|bytes| String::from_utf8(bytes).ok())
                            .unwrap_or_default();
                        if decoded.contains(&format!("auth=Bearer {accepted_token}")) {
                            let _ = write_half.write_all(b"235 2.7.0 Accepted\r\n").await;
                        } else {
                            let _ = write_half
                                .write_all(b"535 5.7.8 Username and Password not accepted\r\n")
                                .await;
                        }
                    } else if upper.starts_with("AUTH PLAIN") {
                        let b64 = trimmed.split_whitespace().nth(2).unwrap_or("");
                        let decoded = BASE64_STANDARD
                            .decode(b64)
                            .ok()
                            .and_then(|bytes| String::from_utf8(bytes).ok())
                            .unwrap_or_default();
                        if decoded.contains(accepted_password) {
                            let _ = write_half.write_all(b"235 2.7.0 Accepted\r\n").await;
                        } else {
                            let _ = write_half.write_all(b"535 5.7.8 Bad credentials\r\n").await;
                        }
                    } else if upper.starts_with("MAIL FROM") || upper.starts_with("RCPT TO") {
                        let _ = write_half.write_all(b"250 OK\r\n").await;
                    } else if upper == "DATA" {
                        let _ = write_half
                            .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                            .await;
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                break;
                            }
                            if line == ".\r\n" || line == ".\n" {
                                delivered.fetch_add(1, Ordering::SeqCst);
                                let _ = write_half.write_all(b"250 OK queued\r\n").await;
                                break;
                            }
                        }
                    } else if upper == "NOOP" {
                        let _ = write_half.write_all(b"250 OK\r\n").await;
                    } else if upper == "QUIT" {
                        let _ = write_half.write_all(b"221 Bye\r\n").await;
                        break;
                    } else {
                        let _ = write_half.write_all(b"250 OK\r\n").await;
                    }
                }
            });
        }
    });

    (port, delivered)
}

#[tokio::test]
async fn unified_google_oauth_xoauth2_imap_smtp_caldav_refresh_and_app_password_fallback() {
    let (acceptor, ca_der) = generate_localhost_tls();
    let (imap_port, imap_error_acks) =
        spawn_xoauth2_imap_server(acceptor.clone(), "ya29.fresh", "abcdefghijklmnop").await;
    let (smtp_port, smtp_delivered) =
        spawn_xoauth2_smtp_server(acceptor, "ya29.fresh", "abcdefghijklmnop").await;

    let oauth_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "ya29.fresh",
            "expires_in": 3600,
            "token_type": "Bearer"
        })))
        .mount(&oauth_server)
        .await;

    let caldav_server = MockServer::start().await;
    let encoded_principal_path = "/caldav/v2/alice%40gmail.com/user";
    let decoded_principal_path = "/caldav/v2/alice@gmail.com/user";
    let encoded_home_path = "/caldav/v2/alice%40gmail.com/events/";
    let decoded_home_path = "/caldav/v2/alice@gmail.com/events/";
    let cal_path = "/caldav/v2/alice%40gmail.com/events/primary/";

    Mock::given(method("GET"))
        .and(path("/.well-known/caldav"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&caldav_server)
        .await;
    for principal in [encoded_principal_path, decoded_principal_path] {
        Mock::given(method("PROPFIND"))
            .and(path(principal))
            .and(header("authorization", "Bearer ya29.fresh"))
            .respond_with(
                ResponseTemplate::new(207)
                    .insert_header("content-type", "application/xml; charset=utf-8")
                    .set_body_string(google_principal_xml(
                        encoded_principal_path,
                        encoded_home_path,
                    )),
            )
            .mount(&caldav_server)
            .await;
    }
    for home in [encoded_home_path, decoded_home_path] {
        Mock::given(method("PROPFIND"))
            .and(path(home))
            .and(header("authorization", "Bearer ya29.fresh"))
            .respond_with(
                ResponseTemplate::new(207)
                    .insert_header("content-type", "application/xml; charset=utf-8")
                    .set_body_string(google_calendars_xml(cal_path)),
            )
            .mount(&caldav_server)
            .await;
        Mock::given(method("OPTIONS"))
            .and(path(home))
            .and(header("authorization", "Bearer ya29.fresh"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("DAV", "1, 2, calendar-access, calendar-auto-schedule"),
            )
            .mount(&caldav_server)
            .await;
    }

    let oauth_config = GoogleOAuthClientConfig {
        client_id: "test-google-desktop-client-id".to_string(),
        client_secret: Some("test-secret".to_string()),
        auth_endpoint: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
        token_endpoint: format!("{}/token", oauth_server.uri()),
    };

    // Start with a stale token that IMAP rejects with a Google base64 error continuation challenge.
    let shared_source: Arc<dyn BearerTokenProvider> = Arc::new(
        GoogleOAuthTokenSource::new(
            oauth_config.clone(),
            "1//shared-refresh",
            Some("ya29.stale".to_string()),
            Some(Utc::now() + ChronoDuration::hours(1)),
        )
        .expect("token source"),
    );

    let mut imap_smtp = ImapSmtpConfig::standard("alice@gmail.com", "127.0.0.1", "127.0.0.1");
    imap_smtp.imap_port = imap_port;
    imap_smtp.smtp_port = smtp_port;
    imap_smtp.server_name_override = Some("localhost".to_string());
    imap_smtp.custom_ca_der = Some(ca_der.clone());

    let caldav = CalDavConfig::dynamic_bearer(
        format!("{}/caldav/v2/alice%40gmail.com/user", caldav_server.uri()),
        Arc::clone(&shared_source),
    )
    .with_insecure_http(true);

    let report = verify_imap_smtp_caldav_connection(
        &AccountConnection {
            imap_smtp: imap_smtp.clone(),
            auth: ImapAuth::dynamic_xoauth2("alice@gmail.com", Arc::clone(&shared_source)),
            caldav: Some(caldav),
        },
        ProbeTimeouts::default(),
    )
    .await
    .expect("unified XOAUTH2 + CalDAV v2 verification should auto-refresh and succeed");

    assert_eq!(report.mailbox_count, 1);
    assert_eq!(report.calendar_count, Some(1));
    assert_eq!(imap_error_acks.load(Ordering::SeqCst), 1);

    // Verify SMTP send_raw_smtp retries once after 535 when starting with a stale token.
    let stale_smtp_source: Arc<dyn BearerTokenProvider> = Arc::new(
        GoogleOAuthTokenSource::new(
            oauth_config,
            "1//smtp-refresh",
            Some("ya29.stale".to_string()),
            Some(Utc::now() + ChronoDuration::hours(1)),
        )
        .expect("smtp token source"),
    );
    let raw_mail = b"From: alice@gmail.com\r\nTo: bob@example.com\r\nSubject: Hi\r\n\r\nHello\r\n";
    send_raw_smtp(
        &imap_smtp,
        &ImapAuth::dynamic_xoauth2("alice@gmail.com", stale_smtp_source),
        raw_mail,
    )
    .await
    .expect("SMTP XOAUTH2 send should auto-refresh on 535 and succeed");
    assert_eq!(smtp_delivered.load(Ordering::SeqCst), 1);

    // Verify invalid_grant on refresh maps to AuthRevoked.
    let revoked_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": "invalid_grant",
            "error_description": "Token has been expired or revoked."
        })))
        .mount(&revoked_server)
        .await;
    let revoked_source: Arc<dyn BearerTokenProvider> = Arc::new(
        GoogleOAuthTokenSource::new(
            GoogleOAuthClientConfig {
                client_id: "test-google-desktop-client-id".to_string(),
                client_secret: Some("test-secret".to_string()),
                auth_endpoint: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
                token_endpoint: format!("{}/token", revoked_server.uri()),
            },
            "1//revoked-refresh",
            Some("ya29.stale".to_string()),
            Some(Utc::now() + ChronoDuration::hours(1)),
        )
        .expect("revoked token source"),
    );
    let revoked_err = send_raw_smtp(
        &imap_smtp,
        &ImapAuth::dynamic_xoauth2("alice@gmail.com", revoked_source),
        raw_mail,
    )
    .await
    .expect_err("invalid_grant must return AuthRevoked");
    assert!(
        matches!(revoked_err, ConnectorError::AuthRevoked(_)),
        "got: {revoked_err}"
    );

    // Verify seamless App-Password fallback (ImapAuth::Login) still works against the same servers.
    let fallback_report = verify_imap_smtp_caldav_connection(
        &AccountConnection {
            imap_smtp: imap_smtp.clone(),
            auth: ImapAuth::Login {
                username: "alice@gmail.com".to_string(),
                password: zeroize::Zeroizing::new("abcdefghijklmnop".to_string()),
            },
            caldav: None,
        },
        ProbeTimeouts::default(),
    )
    .await
    .expect("App-Password fallback verification should succeed");
    assert_eq!(fallback_report.mailbox_count, 1);
    assert_eq!(fallback_report.calendar_count, None);
}

#[tokio::test]
async fn google_caldav_v2_survives_404_propstats_unencoded_hrefs_and_options_404() {
    let server = MockServer::start().await;
    let principal_encoded = "/caldav/v2/user%40example.com/user";
    let principal_decoded = "/caldav/v2/user@example.com/user";
    let home_decoded = "/caldav/v2/user@example.com/";
    let root_hits = Arc::new(AtomicUsize::new(0));
    let root_hits_clone = Arc::clone(&root_hits);

    Mock::given(method("PROPFIND"))
        .and(path("/"))
        .respond_with(move |_: &Request| {
            root_hits_clone.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(404)
        })
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/.well-known/caldav"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    for principal in [principal_encoded, principal_decoded] {
        Mock::given(method("PROPFIND"))
            .and(path(principal))
            .and(header("authorization", "Bearer ya29.google-v2"))
            .respond_with(move |req: &Request| {
                let body = String::from_utf8_lossy(&req.body);
                if body.contains("current-user-principal") {
                    // Simulate Google CalDAV v2 returning 404 propstat for current-user-principal
                    // on the explicit /caldav/v2/{calid}/user principal endpoint.
                    ResponseTemplate::new(207)
                        .insert_header("content-type", "application/xml; charset=utf-8")
                        .set_body_string(
                            r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/caldav/v2/user@example.com/user</D:href>
    <D:propstat>
      <D:prop><D:current-user-principal/></D:prop>
      <D:status>HTTP/1.1 404 Not Found</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#,
                        )
                } else {
                    ResponseTemplate::new(207)
                        .insert_header("content-type", "application/xml; charset=utf-8")
                        .set_body_string(
                            r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/caldav/v2/user@example.com/user</D:href>
    <D:propstat>
      <D:prop>
        <C:calendar-home-set>
          <D:href>
            /caldav/v2/user@example.com/
          </D:href>
        </C:calendar-home-set>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
    <D:propstat>
      <D:prop><D:displayname/></D:prop>
      <D:status>HTTP/1.1 404 Not Found</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#,
                        )
                }
            })
            .mount(&server)
            .await;

        Mock::given(method("OPTIONS"))
            .and(path(principal))
            .and(header("authorization", "Bearer ya29.google-v2"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("DAV", "1, 2, calendar-access, calendar-auto-schedule"),
            )
            .mount(&server)
            .await;
    }

    // Google ESF rejects OPTIONS on /caldav/v2/{calid}/ with 404.
    Mock::given(method("OPTIONS"))
        .and(path(home_decoded))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    Mock::given(method("PROPFIND"))
        .and(path(home_decoded))
        .and(header("authorization", "Bearer ya29.google-v2"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("content-type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:A="http://apple.com/ns/ical/">
  <D:response>
    <D:href>/caldav/v2/user@example.com/</D:href>
    <D:propstat>
      <D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
    <D:propstat>
      <D:prop><A:calendar-color/><D:getetag/></D:prop>
      <D:status>HTTP/1.1 404 Not Found</D:status>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/caldav/v2/user@example.com/user</D:href>
    <D:propstat>
      <D:prop><D:resourcetype><D:principal/></D:resourcetype></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
    <D:propstat>
      <D:prop><A:calendar-color/><D:getetag/></D:prop>
      <D:status>HTTP/1.1 404 Not Found</D:status>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/caldav/v2/user@example.com/outbox/</D:href>
    <D:propstat>
      <D:prop><D:resourcetype><D:collection/><C:schedule-outbox/></D:resourcetype></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/caldav/v2/user@example.com/events/</D:href>
    <D:propstat>
      <D:prop>
        <D:resourcetype><D:collection/><C:calendar/></D:resourcetype>
        <D:displayname>Primary</D:displayname>
        <C:supported-calendar-component-set><C:comp name="VEVENT"/></C:supported-calendar-component-set>
        <D:current-user-privilege-set><D:privilege><D:write/></D:privilege></D:current-user-privilege-set>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
    <D:propstat>
      <D:prop><A:calendar-color/><D:getetag/></D:prop>
      <D:status>HTTP/1.1 404 Not Found</D:status>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/caldav/v2/holidays%23group@group.v.calendar.google.com/events/</D:href>
    <D:propstat>
      <D:prop>
        <D:resourcetype><D:collection/><C:calendar/></D:resourcetype>
        <D:displayname>Holidays</D:displayname>
        <D:current-user-privilege-set><D:privilege><D:read/></D:privilege></D:current-user-privilege-set>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
    <D:propstat>
      <D:prop><A:calendar-color/></D:prop>
      <D:status>HTTP/1.1 404 Not Found</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#,
                ),
        )
        .mount(&server)
        .await;

    let config = CalDavConfig::bearer(
        format!("{}{}", server.uri(), principal_encoded),
        "ya29.google-v2",
    )
    .with_insecure_http(true);

    let mut transport = CalDavTransport::new(&config).expect("transport");
    let info = transport
        .discover()
        .await
        .expect("discover must tolerate 404 propstats, padded hrefs, and OPTIONS 404 on home");
    assert_eq!(root_hits.load(Ordering::SeqCst), 0, "must never PROPFIND /");
    assert_eq!(info.principal_href, principal_decoded);
    assert_eq!(info.calendar_home_set_href, home_decoded);
    assert!(info.supports_calendar_auto_schedule);

    let calendars = transport
        .find_calendars(&info.calendar_home_set_href)
        .await
        .expect("find_calendars must ignore 404 propstats and non-calendar siblings");
    assert_eq!(calendars.len(), 2);
    assert_eq!(
        calendars[0].collection.href,
        "/caldav/v2/user@example.com/events/"
    );
    assert!(calendars[0].is_writable);
    assert_eq!(
        calendars[1].collection.href,
        "/caldav/v2/holidays%23group@group.v.calendar.google.com/events/"
    );
    assert!(!calendars[1].is_writable);

    let count = verify_google_caldav_oauth(&config, ProbeTimeouts::default())
        .await
        .expect("probe_caldav succeeds on realistic Google CalDAV v2 response");
    assert_eq!(count, 2);
}

#[tokio::test]
async fn google_caldav_v2_falls_back_to_events_collection_when_home_propfind_returns_404() {
    let server = MockServer::start().await;
    let principal_encoded = "/caldav/v2/user%40example.com/user";
    let home_decoded = "/caldav/v2/user@example.com/";
    let events_decoded = "/caldav/v2/user@example.com/events/";

    Mock::given(method("PROPFIND"))
        .and(path(principal_encoded))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("content-type", "application/xml; charset=utf-8")
                .set_body_string(google_principal_xml(
                    "/caldav/v2/user@example.com/user",
                    home_decoded,
                )),
        )
        .mount(&server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path("/caldav/v2/user@example.com/user"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("content-type", "application/xml; charset=utf-8")
                .set_body_string(google_principal_xml(
                    "/caldav/v2/user@example.com/user",
                    home_decoded,
                )),
        )
        .mount(&server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path(home_decoded))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path(events_decoded))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("content-type", "application/xml; charset=utf-8")
                .set_body_string(google_calendars_xml(events_decoded)),
        )
        .mount(&server)
        .await;

    let config = CalDavConfig::bearer(
        format!("{}{}", server.uri(), principal_encoded),
        "ya29.google-v2",
    )
    .with_insecure_http(true);

    let count = verify_google_caldav_oauth(&config, ProbeTimeouts::default())
        .await
        .expect("fallback to /events/ discovers primary calendar");
    assert_eq!(count, 1);
}

#[tokio::test]
async fn gmail_smtp_xoauth2_334_challenge_aborts_refreshes_and_retries_to_235() {
    let (acceptor, ca_der) = generate_localhost_tls();
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind smtp");
    let smtp_port = listener.local_addr().expect("local_addr").port();
    let challenge_aborts = Arc::new(AtomicUsize::new(0));
    let challenge_aborts_srv = Arc::clone(&challenge_aborts);
    let delivered = Arc::new(AtomicUsize::new(0));
    let delivered_srv = Arc::clone(&delivered);

    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let aborts = Arc::clone(&challenge_aborts_srv);
            let delivered = Arc::clone(&delivered_srv);
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let (read_half, mut write_half) = tokio::io::split(tls);
                let mut reader = BufReader::new(read_half);
                let _ = write_half
                    .write_all(b"220 smtp.gmail.com ESMTP mock\r\n")
                    .await;
                let mut line = String::new();
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    let upper = trimmed.to_ascii_uppercase();
                    if upper.starts_with("EHLO") {
                        let _ = write_half
                            .write_all(b"250-smtp.gmail.com\r\n250 AUTH XOAUTH2\r\n")
                            .await;
                    } else if upper.starts_with("AUTH XOAUTH2") {
                        let b64 = trimmed.split_whitespace().nth(2).unwrap_or("");
                        let decoded = BASE64_STANDARD
                            .decode(b64)
                            .ok()
                            .and_then(|bytes| String::from_utf8(bytes).ok())
                            .unwrap_or_default();
                        if decoded.contains("auth=Bearer ya29.fresh-334") {
                            let _ = write_half.write_all(b"235 2.7.0 Accepted\r\n").await;
                        } else {
                            // Exact Gmail two-step XOAUTH2 challenge-abort sequence.
                            let _ = write_half
                                .write_all(b"334 eyJzdGF0dXMiOiI0MDAiLCJzY2hlbWVzIjoiQmVhcmVyIiwic2NvcGUiOiJodHRwczovL21haWwuZ29vZ2xlLmNvbS8ifQ==\r\n")
                                .await;
                            line.clear();
                            if reader.read_line(&mut line).await.unwrap_or(0) > 0 && line == "\r\n"
                            {
                                aborts.fetch_add(1, Ordering::SeqCst);
                                let _ = write_half
                                    .write_all(b"535 5.7.8 Username and Password not accepted\r\n")
                                    .await;
                            }
                        }
                    } else if upper.starts_with("MAIL FROM") || upper.starts_with("RCPT TO") {
                        let _ = write_half.write_all(b"250 OK\r\n").await;
                    } else if upper == "DATA" {
                        let _ = write_half.write_all(b"354 Go ahead\r\n").await;
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                break;
                            }
                            if line == ".\r\n" {
                                delivered.fetch_add(1, Ordering::SeqCst);
                                let _ = write_half.write_all(b"250 OK queued\r\n").await;
                                break;
                            }
                        }
                    } else if upper == "NOOP" {
                        let _ = write_half.write_all(b"250 OK\r\n").await;
                    } else if upper == "QUIT" {
                        let _ = write_half.write_all(b"221 Bye\r\n").await;
                        break;
                    } else {
                        let _ = write_half.write_all(b"250 OK\r\n").await;
                    }
                }
            });
        }
    });

    let token_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "ya29.fresh-334",
            "expires_in": 3600,
            "token_type": "Bearer"
        })))
        .mount(&token_server)
        .await;

    let oauth_config = GoogleOAuthClientConfig {
        client_id: "test-client".to_string(),
        client_secret: Some("test-secret".to_string()),
        auth_endpoint: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
        token_endpoint: format!("{}/token", token_server.uri()),
    };
    let source: Arc<dyn BearerTokenProvider> = Arc::new(
        GoogleOAuthTokenSource::new(
            oauth_config,
            "1//refresh-334",
            Some("ya29.expired-334".to_string()),
            Some(Utc::now() + ChronoDuration::hours(1)),
        )
        .expect("token source"),
    );

    let mut config = ImapSmtpConfig::standard("alice@gmail.com", "127.0.0.1", "127.0.0.1");
    config.smtp_port = smtp_port;
    config.server_name_override = Some("localhost".to_string());
    config.custom_ca_der = Some(ca_der);

    let raw_mail = b"From: alice@gmail.com\r\nTo: bob@example.com\r\nSubject: Hi\r\n\r\nHello\r\n";
    send_raw_smtp(
        &config,
        &ImapAuth::dynamic_xoauth2("alice@gmail.com", source),
        raw_mail,
    )
    .await
    .expect("SMTP XOAUTH2 must abort Gmail 334 challenge, refresh token, and succeed");

    assert_eq!(challenge_aborts.load(Ordering::SeqCst), 1);
    assert_eq!(delivered.load(Ordering::SeqCst), 1);

    // Persistent 334 rejection on a static bad token must map to AuthRevoked, never Refused.
    let err = send_raw_smtp(
        &config,
        &ImapAuth::XOAuth2 {
            username: "alice@gmail.com".to_string(),
            access_token: zeroize::Zeroizing::new("ya29.still-bad".to_string()),
        },
        raw_mail,
    )
    .await
    .expect_err("persistent 334 challenge must fail");
    assert!(
        matches!(err, ConnectorError::AuthRevoked(_)),
        "expected AuthRevoked, got: {err:?}"
    );
    assert_eq!(challenge_aborts.load(Ordering::SeqCst), 2);
}

#[test]
fn google_oauth_scopes_map_all_service_combinations() {
    use pigeon_core::model::GoogleSignInServices;

    assert_eq!(
        GoogleOAuthScopes::from_services(GoogleSignInServices::ALL),
        Some(GoogleOAuthScopes::MailAndCalendar)
    );
    assert_eq!(
        GoogleOAuthScopes::from_services(GoogleSignInServices::MAIL_ONLY),
        Some(GoogleOAuthScopes::MailOnly)
    );
    assert_eq!(
        GoogleOAuthScopes::from_services(GoogleSignInServices::CALENDAR_ONLY),
        Some(GoogleOAuthScopes::CalendarOnly)
    );
    assert_eq!(
        GoogleOAuthScopes::from_services(GoogleSignInServices {
            mail: false,
            calendar: false,
        }),
        None
    );

    let mail_only = GoogleOAuthScopes::MailOnly.as_scope_param();
    assert!(mail_only.contains(GOOGLE_GMAIL_MODIFY_SCOPE));
    assert!(mail_only.contains(GOOGLE_GMAIL_SEND_SCOPE));
    assert!(mail_only.contains(GOOGLE_GMAIL_SETTINGS_BASIC_SCOPE));
    assert!(mail_only.contains(GOOGLE_MAIL_OAUTH_SCOPE));
    assert!(!mail_only.contains(GOOGLE_CALENDAR_OAUTH_SCOPE));

    let cal_only = GoogleOAuthScopes::CalendarOnly.as_scope_param();
    assert!(cal_only.contains(GOOGLE_CALENDAR_OAUTH_SCOPE));
    assert!(!cal_only.contains(GOOGLE_GMAIL_MODIFY_SCOPE));
    assert!(!cal_only.contains(GOOGLE_MAIL_OAUTH_SCOPE));

    assert!(
        validate_granted_scopes(
            GoogleOAuthScopes::MailAndCalendar,
            Some("https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.send https://www.googleapis.com/auth/gmail.settings.basic https://www.googleapis.com/auth/calendar openid email profile"),
        )
        .is_ok()
    );
    assert!(
        validate_granted_scopes(
            GoogleOAuthScopes::MailAndCalendar,
            Some("https://mail.google.com/ https://www.googleapis.com/auth/calendar openid email profile"),
        )
        .is_ok(),
        "legacy v0.0.1 mail.google.com tokens must remain valid without forced re-login"
    );
    assert!(
        validate_granted_scopes(
            GoogleOAuthScopes::MailOnly,
            Some("https://mail.google.com/ openid email"),
        )
        .is_ok()
    );
    assert!(
        validate_granted_scopes(
            GoogleOAuthScopes::MailOnly,
            Some("https://www.googleapis.com/auth/gmail.modify openid email"),
        )
        .is_ok()
    );
}

#[tokio::test]
async fn google_oauth_rejects_partial_consent_when_required_scope_is_unchecked() {
    for (granted_scope, expected_missing) in [
        ("https://mail.google.com/ openid email", "Google Calendar"),
        (
            "https://www.googleapis.com/auth/calendar openid email",
            "Gmail",
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "ya29.partial",
                "expires_in": 3600,
                "refresh_token": "1//partial-refresh",
                "scope": granted_scope,
                "token_type": "Bearer"
            })))
            .mount(&server)
            .await;

        let mut config = GoogleOAuthClientConfig::new("test-client", Some("secret".to_string()));
        config.token_endpoint = format!("{}/token", server.uri());
        let (authorize_url, pending) = start_loopback_flow_with_scopes(
            config,
            Some("user@example.com"),
            GoogleOAuthScopes::MailAndCalendar,
        )
        .await
        .expect("start loopback flow");
        let parsed = Url::parse(&authorize_url).expect("parse auth url");
        let state = parsed
            .query_pairs()
            .find_map(|(k, v)| (k == "state").then(|| v.into_owned()))
            .expect("state");
        let redirect_uri = pending.redirect_uri().to_string();

        let callback_task = tokio::spawn(async move {
            let client = reqwest::Client::new();
            let _ = client
                .get(format!("{redirect_uri}?code=test-code&state={state}"))
                .send()
                .await;
        });

        let err = pending
            .wait_and_exchange(CancellationToken::new(), Duration::from_secs(5))
            .await
            .expect_err("partial consent must fail");
        let _ = callback_task.await;
        assert!(
            matches!(err, ConnectorError::AuthRevoked(_)),
            "expected AuthRevoked, got: {err:?}"
        );
        assert!(
            err.detail().contains(expected_missing),
            "expected error mentioning {expected_missing}, got: {}",
            err.detail()
        );
    }
}

#[tokio::test]
async fn caldav_protocol_auth_and_xml_errors_map_to_truthful_probe_failures() {
    use pigeon_connector::caldav::CalDavConfig;
    use pigeon_connector::{ProbeFailure, ProbeTimeouts, verify_google_caldav_oauth};

    struct RevokedTokenSource;
    #[async_trait::async_trait]
    impl BearerTokenProvider for RevokedTokenSource {
        async fn bearer_token(&self) -> Result<zeroize::Zeroizing<String>, ConnectorError> {
            Err(ConnectorError::AuthRevoked(
                "invalid_grant: token expired or revoked".to_string(),
            ))
        }
        async fn invalidate_and_refresh(
            &self,
        ) -> Result<zeroize::Zeroizing<String>, ConnectorError> {
            self.bearer_token().await
        }
    }

    let revoked_cfg = CalDavConfig::dynamic_bearer(
        "http://127.0.0.1:9/caldav/v2/user%40example.com/user",
        Arc::new(RevokedTokenSource),
    );
    let err = verify_google_caldav_oauth(&revoked_cfg, ProbeTimeouts::default())
        .await
        .expect_err("revoked oauth token must fail");
    assert!(
        matches!(err.failure, ProbeFailure::SignInRejected { .. }),
        "expected SignInRejected, got: {:?}",
        err.failure
    );

    let bad_xml_server = MockServer::start().await;
    Mock::given(method("PROPFIND"))
        .and(path("/caldav/v2/user@example.com/user"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("content-type", "application/xml")
                .set_body_string("<not-valid-xml"),
        )
        .mount(&bad_xml_server)
        .await;
    struct ValidTokenSource;
    #[async_trait::async_trait]
    impl BearerTokenProvider for ValidTokenSource {
        async fn bearer_token(&self) -> Result<zeroize::Zeroizing<String>, ConnectorError> {
            Ok(zeroize::Zeroizing::new("ya29.valid".to_string()))
        }
        async fn invalidate_and_refresh(
            &self,
        ) -> Result<zeroize::Zeroizing<String>, ConnectorError> {
            self.bearer_token().await
        }
    }

    let xml_cfg = CalDavConfig::dynamic_bearer(
        format!("{}/caldav/v2/user%40example.com/user", bad_xml_server.uri()),
        Arc::new(ValidTokenSource),
    );
    let xml_err = verify_google_caldav_oauth(&xml_cfg, ProbeTimeouts::default())
        .await
        .expect_err("malformed XML must fail");
    assert!(
        matches!(xml_err.failure, ProbeFailure::UnexpectedReply(_)),
        "expected UnexpectedReply for XML parse error, got: {:?}",
        xml_err.failure
    );
}

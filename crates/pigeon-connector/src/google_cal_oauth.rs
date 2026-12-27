use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use pigeon_core::model::GoogleSignInServices;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use url::{Url, form_urlencoded};
use zeroize::Zeroizing;

use crate::driver::ConnectorError;

pub const GOOGLE_OAUTH_AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const GOOGLE_OAUTH_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
pub const GOOGLE_OAUTH_USERINFO_ENDPOINT: &str = "https://openidconnect.googleapis.com/v1/userinfo";
pub const GOOGLE_MAIL_OAUTH_SCOPE: &str = "https://mail.google.com/";
pub const GOOGLE_GMAIL_MODIFY_SCOPE: &str = "https://www.googleapis.com/auth/gmail.modify";
pub const GOOGLE_GMAIL_SEND_SCOPE: &str = "https://www.googleapis.com/auth/gmail.send";
pub const GOOGLE_GMAIL_SETTINGS_BASIC_SCOPE: &str =
    "https://www.googleapis.com/auth/gmail.settings.basic";
pub const GOOGLE_CALENDAR_OAUTH_SCOPE: &str = "https://www.googleapis.com/auth/calendar";
pub const GOOGLE_CLIENT_ID_ENV: &str = "PIGEON_GOOGLE_CLIENT_ID";
pub const GOOGLE_CLIENT_SECRET_ENV: &str = "PIGEON_GOOGLE_CLIENT_SECRET";
pub const GOOGLE_CALENDAR_CLIENT_ID_ENV: &str = "PIGEON_GOOGLE_CALENDAR_CLIENT_ID";
pub const GOOGLE_CALENDAR_CLIENT_SECRET_ENV: &str = "PIGEON_GOOGLE_CALENDAR_CLIENT_SECRET";

const REFRESH_LEEWAY_SECS: i64 = 60;
const MAX_CALLBACK_REQUEST_BYTES: usize = 16 * 1024;
const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(5);
const TOKEN_HTTP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GoogleOAuthScopes {
    MailAndCalendar,
    MailOnly,
    #[default]
    CalendarOnly,
}

impl GoogleOAuthScopes {
    pub fn from_services(services: GoogleSignInServices) -> Option<Self> {
        match (services.mail, services.calendar) {
            (true, true) => Some(Self::MailAndCalendar),
            (true, false) => Some(Self::MailOnly),
            (false, true) => Some(Self::CalendarOnly),
            (false, false) => None,
        }
    }

    pub fn services(self) -> GoogleSignInServices {
        match self {
            Self::MailAndCalendar => GoogleSignInServices::ALL,
            Self::MailOnly => GoogleSignInServices::MAIL_ONLY,
            Self::CalendarOnly => GoogleSignInServices::CALENDAR_ONLY,
        }
    }

    pub fn as_scope_param(self) -> &'static str {
        match self {
            Self::MailAndCalendar => {
                "https://mail.google.com/ https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.send https://www.googleapis.com/auth/gmail.settings.basic https://www.googleapis.com/auth/calendar openid email profile"
            }
            Self::MailOnly => {
                "https://mail.google.com/ https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.send https://www.googleapis.com/auth/gmail.settings.basic openid email profile"
            }
            Self::CalendarOnly => "https://www.googleapis.com/auth/calendar openid email profile",
        }
    }

    pub fn includes_mail(self) -> bool {
        matches!(self, Self::MailAndCalendar | Self::MailOnly)
    }

    pub fn includes_calendar(self) -> bool {
        matches!(self, Self::MailAndCalendar | Self::CalendarOnly)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleUserInfo {
    pub email: String,
    pub display_name: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct GoogleOAuthClientConfig {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub auth_endpoint: String,
    pub token_endpoint: String,
}

impl GoogleOAuthClientConfig {
    pub fn new(client_id: impl Into<String>, client_secret: Option<String>) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: non_empty(client_secret),
            auth_endpoint: GOOGLE_OAUTH_AUTH_ENDPOINT.to_string(),
            token_endpoint: GOOGLE_OAUTH_TOKEN_ENDPOINT.to_string(),
        }
    }
}

impl fmt::Debug for GoogleOAuthClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleOAuthClientConfig")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("auth_endpoint", &self.auth_endpoint)
            .field("token_endpoint", &self.token_endpoint)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct GoogleCalendarOAuthTokens {
    pub refresh_token: Zeroizing<String>,
    pub access_token: Zeroizing<String>,
    pub expires_at: DateTime<Utc>,
}

impl fmt::Debug for GoogleCalendarOAuthTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleCalendarOAuthTokens")
            .field("refresh_token", &"[REDACTED]")
            .field("access_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[async_trait]
pub trait BearerTokenProvider: Send + Sync {
    async fn bearer_token(&self) -> Result<Zeroizing<String>, ConnectorError>;

    async fn invalidate_and_refresh(&self) -> Result<Zeroizing<String>, ConnectorError>;
}

pub fn google_caldav_v2_principal_url(email: &str) -> String {
    let encoded = percent_encode_path_segment(email.trim());
    format!("https://apidata.googleusercontent.com/caldav/v2/{encoded}/user")
}

pub fn resolve_google_oauth_client(
    override_config: Option<GoogleOAuthClientConfig>,
) -> Option<GoogleOAuthClientConfig> {
    resolve_google_oauth_client_with_dotenv(override_config, Path::new(".env"))
}

pub fn resolve_google_calendar_oauth_client(
    override_config: Option<GoogleOAuthClientConfig>,
) -> Option<GoogleOAuthClientConfig> {
    resolve_google_oauth_client(override_config)
}

pub fn resolve_google_oauth_client_with_dotenv(
    override_config: Option<GoogleOAuthClientConfig>,
    dotenv_path: &Path,
) -> Option<GoogleOAuthClientConfig> {
    if let Some(config) = override_config
        && !config.client_id.trim().is_empty()
    {
        return Some(GoogleOAuthClientConfig {
            client_id: config.client_id.trim().to_string(),
            client_secret: non_empty(config.client_secret),
            auth_endpoint: config.auth_endpoint,
            token_endpoint: config.token_endpoint,
        });
    }

    if let Some(client_id) = non_empty(std::env::var(GOOGLE_CLIENT_ID_ENV).ok()) {
        let client_secret = non_empty(std::env::var(GOOGLE_CLIENT_SECRET_ENV).ok())
            .or_else(|| non_empty(std::env::var(GOOGLE_CALENDAR_CLIENT_SECRET_ENV).ok()));
        return Some(GoogleOAuthClientConfig::new(client_id, client_secret));
    }

    if let Some(client_id) = non_empty(std::env::var(GOOGLE_CALENDAR_CLIENT_ID_ENV).ok()) {
        let client_secret = non_empty(std::env::var(GOOGLE_CALENDAR_CLIENT_SECRET_ENV).ok())
            .or_else(|| non_empty(std::env::var(GOOGLE_CLIENT_SECRET_ENV).ok()));
        return Some(GoogleOAuthClientConfig::new(client_id, client_secret));
    }

    if let Some(dotenv) = parse_dotenv_file(dotenv_path) {
        if let Some(client_id) = non_empty(dotenv.get(GOOGLE_CLIENT_ID_ENV).cloned()) {
            let client_secret = non_empty(dotenv.get(GOOGLE_CLIENT_SECRET_ENV).cloned())
                .or_else(|| non_empty(dotenv.get(GOOGLE_CALENDAR_CLIENT_SECRET_ENV).cloned()));
            return Some(GoogleOAuthClientConfig::new(client_id, client_secret));
        }
        if let Some(client_id) = non_empty(dotenv.get(GOOGLE_CALENDAR_CLIENT_ID_ENV).cloned()) {
            let client_secret = non_empty(dotenv.get(GOOGLE_CALENDAR_CLIENT_SECRET_ENV).cloned())
                .or_else(|| non_empty(dotenv.get(GOOGLE_CLIENT_SECRET_ENV).cloned()));
            return Some(GoogleOAuthClientConfig::new(client_id, client_secret));
        }
    }

    if let Some(client_id) =
        non_empty(option_env!("PIGEON_GOOGLE_CLIENT_ID").map(ToString::to_string))
    {
        let client_secret = non_empty(
            option_env!("PIGEON_GOOGLE_CLIENT_SECRET").map(ToString::to_string),
        )
        .or_else(|| {
            non_empty(option_env!("PIGEON_GOOGLE_CALENDAR_CLIENT_SECRET").map(ToString::to_string))
        });
        return Some(GoogleOAuthClientConfig::new(client_id, client_secret));
    }

    if let Some(client_id) =
        non_empty(option_env!("PIGEON_GOOGLE_CALENDAR_CLIENT_ID").map(ToString::to_string))
    {
        let client_secret =
            non_empty(option_env!("PIGEON_GOOGLE_CALENDAR_CLIENT_SECRET").map(ToString::to_string))
                .or_else(|| {
                    non_empty(option_env!("PIGEON_GOOGLE_CLIENT_SECRET").map(ToString::to_string))
                });
        return Some(GoogleOAuthClientConfig::new(client_id, client_secret));
    }

    None
}

pub async fn fetch_google_userinfo(access_token: &str) -> Result<GoogleUserInfo, ConnectorError> {
    fetch_google_userinfo_from(GOOGLE_OAUTH_USERINFO_ENDPOINT, access_token).await
}

pub async fn fetch_google_userinfo_from(
    userinfo_endpoint: &str,
    access_token: &str,
) -> Result<GoogleUserInfo, ConnectorError> {
    #[derive(Deserialize)]
    struct UserInfoPayload {
        email: Option<String>,
        name: Option<String>,
    }

    let http = build_token_http_client()?;
    let response = http
        .get(userinfo_endpoint)
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|err| {
            ConnectorError::Transient(format!("Google userinfo request failed: {err}"))
        })?;

    let status = response.status();
    let body = response.bytes().await.map_err(|err| {
        ConnectorError::Transient(format!("Google userinfo response read failed: {err}"))
    })?;

    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(ConnectorError::AuthRevoked(
            "Google userinfo endpoint returned HTTP 401".to_string(),
        ));
    }
    if status.is_server_error()
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
    {
        return Err(ConnectorError::Transient(format!(
            "Google userinfo endpoint returned HTTP {status}"
        )));
    }
    if !status.is_success() {
        return Err(ConnectorError::Permanent(format!(
            "Google userinfo endpoint returned HTTP {status}"
        )));
    }

    let payload: UserInfoPayload = serde_json::from_slice(&body)
        .map_err(|err| ConnectorError::Permanent(format!("invalid Google userinfo JSON: {err}")))?;
    let email = non_empty(payload.email).ok_or_else(|| {
        ConnectorError::Permanent("Google userinfo response did not include an email".to_string())
    })?;
    Ok(GoogleUserInfo {
        email,
        display_name: non_empty(payload.name),
    })
}

pub struct PendingLoopbackFlow {
    config: GoogleOAuthClientConfig,
    listener: TcpListener,
    redirect_uri: String,
    code_verifier: Zeroizing<String>,
    state: String,
    scopes: GoogleOAuthScopes,
}

impl PendingLoopbackFlow {
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    pub async fn wait_and_exchange(
        self,
        cancel: CancellationToken,
        wait_timeout: Duration,
    ) -> Result<GoogleCalendarOAuthTokens, ConnectorError> {
        let code = timeout(wait_timeout, self.wait_for_callback_code(&cancel))
            .await
            .map_err(|_| {
                ConnectorError::Transient("Google Calendar sign-in timed out".to_string())
            })??;

        let http = build_token_http_client()?;
        exchange_authorization_code(
            &http,
            &self.config,
            &code,
            &self.redirect_uri,
            &self.code_verifier,
            self.scopes,
        )
        .await
    }

    async fn wait_for_callback_code(
        &self,
        cancel: &CancellationToken,
    ) -> Result<String, ConnectorError> {
        loop {
            let (mut stream, _) = tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(ConnectorError::Permanent("Google Calendar sign-in cancelled".to_string()));
                }
                accepted = self.listener.accept() => {
                    accepted.map_err(|err| {
                        ConnectorError::Transient(format!("loopback OAuth listener failed: {err}"))
                    })?
                }
            };

            let Some(request_target) = read_http_request_target(&mut stream).await else {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    "Invalid OAuth callback request.",
                )
                .await;
                continue;
            };

            let Ok(parsed_url) = Url::parse(&format!("http://127.0.0.1{request_target}")) else {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    "Malformed callback URL.",
                )
                .await;
                continue;
            };

            if parsed_url.path() != "/oauth2callback" {
                write_http_response(
                    &mut stream,
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    "",
                )
                .await;
                continue;
            }

            let query: HashMap<String, String> = parsed_url.query_pairs().into_owned().collect();

            let received_state = query.get("state").map(String::as_str);
            if received_state != Some(self.state.as_str()) {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/html; charset=utf-8",
                    callback_html(
                        "Invalid sign-in state",
                        "This sign-in link does not match the active Pigeon request. Return to Pigeon and try again.",
                    ),
                )
                .await;
                continue;
            }

            if let Some(error) = query.get("error") {
                let detail = query
                    .get("error_description")
                    .map(|desc| format!("{error}: {desc}"))
                    .unwrap_or_else(|| error.clone());
                write_http_response(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    callback_html(
                        "Google sign-in not completed",
                        "You can close this tab and return to Pigeon.",
                    ),
                )
                .await;
                if error == "access_denied" {
                    return Err(ConnectorError::AuthRevoked(format!(
                        "Google authorization denied: {detail}"
                    )));
                }
                return Err(ConnectorError::Permanent(format!(
                    "Google authorization failed: {detail}"
                )));
            }

            let Some(code) = query.get("code").filter(|value| !value.is_empty()) else {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/html; charset=utf-8",
                    callback_html(
                        "Missing authorization code",
                        "Google did not return an authorization code. Return to Pigeon and try again.",
                    ),
                )
                .await;
                continue;
            };

            let connected_title = match self.scopes {
                GoogleOAuthScopes::MailAndCalendar => "Google account connected",
                GoogleOAuthScopes::MailOnly => "Gmail connected",
                GoogleOAuthScopes::CalendarOnly => "Google Calendar connected",
            };
            write_http_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                callback_html(
                    connected_title,
                    "You can close this tab and return to Pigeon.",
                ),
            )
            .await;

            return Ok(code.clone());
        }
    }
}

pub async fn start_loopback_flow(
    config: GoogleOAuthClientConfig,
    login_hint: Option<&str>,
) -> Result<(String, PendingLoopbackFlow), ConnectorError> {
    start_loopback_flow_with_scopes(config, login_hint, GoogleOAuthScopes::CalendarOnly).await
}

pub async fn start_loopback_flow_with_scopes(
    config: GoogleOAuthClientConfig,
    login_hint: Option<&str>,
    scopes: GoogleOAuthScopes,
) -> Result<(String, PendingLoopbackFlow), ConnectorError> {
    if config.client_id.trim().is_empty() {
        return Err(ConnectorError::Permanent(
            "Google OAuth client_id is empty".to_string(),
        ));
    }

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|err| {
        ConnectorError::Transient(format!("failed to bind loopback OAuth listener: {err}"))
    })?;
    let port = listener
        .local_addr()
        .map_err(|err| {
            ConnectorError::Transient(format!(
                "failed to inspect loopback listener address: {err}"
            ))
        })?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/oauth2callback");

    let code_verifier = Zeroizing::new(random_base64url(32)?);
    let code_challenge = pkce_s256_challenge(&code_verifier);
    let state = random_base64url(16)?;

    let mut authorize_url = Url::parse(&config.auth_endpoint).map_err(|err| {
        ConnectorError::Permanent(format!(
            "invalid Google OAuth authorization endpoint '{}': {err}",
            config.auth_endpoint
        ))
    })?;

    {
        let mut pairs = authorize_url.query_pairs_mut();
        pairs.append_pair("client_id", config.client_id.trim());
        pairs.append_pair("redirect_uri", &redirect_uri);
        pairs.append_pair("response_type", "code");
        pairs.append_pair("scope", scopes.as_scope_param());
        pairs.append_pair("code_challenge", &code_challenge);
        pairs.append_pair("code_challenge_method", "S256");
        pairs.append_pair("state", &state);
        pairs.append_pair("access_type", "offline");
        pairs.append_pair("prompt", "consent");
        pairs.append_pair("include_granted_scopes", "true");
        if let Some(hint) = login_hint.map(str::trim).filter(|hint| !hint.is_empty()) {
            pairs.append_pair("login_hint", hint);
        }
    }

    Ok((
        authorize_url.to_string(),
        PendingLoopbackFlow {
            config,
            listener,
            redirect_uri,
            code_verifier,
            state,
            scopes,
        },
    ))
}

struct CachedAccessToken {
    access_token: Option<Zeroizing<String>>,
    expires_at: Option<DateTime<Utc>>,
}

pub struct GoogleOAuthTokenSource {
    config: GoogleOAuthClientConfig,
    refresh_token: Zeroizing<String>,
    http: reqwest::Client,
    cache: Mutex<CachedAccessToken>,
}

impl GoogleOAuthTokenSource {
    pub fn new(
        config: GoogleOAuthClientConfig,
        refresh_token: impl Into<String>,
        initial_access_token: Option<String>,
        initial_expires_at: Option<DateTime<Utc>>,
    ) -> Result<Self, ConnectorError> {
        let refresh_token = Zeroizing::new(refresh_token.into());
        if refresh_token.trim().is_empty() {
            return Err(ConnectorError::AuthRevoked(
                "Google Calendar OAuth refresh token is empty".to_string(),
            ));
        }
        Ok(Self {
            config,
            refresh_token,
            http: build_token_http_client()?,
            cache: Mutex::new(CachedAccessToken {
                access_token: non_empty(initial_access_token).map(Zeroizing::new),
                expires_at: initial_expires_at,
            }),
        })
    }

    pub fn from_tokens(
        config: GoogleOAuthClientConfig,
        tokens: &GoogleCalendarOAuthTokens,
    ) -> Result<Self, ConnectorError> {
        Self::new(
            config,
            tokens.refresh_token.as_str(),
            Some(tokens.access_token.to_string()),
            Some(tokens.expires_at),
        )
    }

    pub async fn cached_access_token(&self) -> Option<(Zeroizing<String>, DateTime<Utc>)> {
        let guard = self.cache.lock().await;
        guard.access_token.clone().zip(guard.expires_at)
    }

    async fn refresh_locked(
        &self,
        cache: &mut CachedAccessToken,
    ) -> Result<Zeroizing<String>, ConnectorError> {
        let (access_token, expires_at) =
            refresh_access_token(&self.http, &self.config, &self.refresh_token).await?;
        cache.access_token = Some(access_token.clone());
        cache.expires_at = Some(expires_at);
        Ok(access_token)
    }
}

#[async_trait]
impl BearerTokenProvider for GoogleOAuthTokenSource {
    async fn bearer_token(&self) -> Result<Zeroizing<String>, ConnectorError> {
        let mut cache = self.cache.lock().await;
        let fresh_cutoff = Utc::now() + chrono::Duration::seconds(REFRESH_LEEWAY_SECS);
        if let (Some(token), Some(expires_at)) = (&cache.access_token, cache.expires_at)
            && expires_at > fresh_cutoff
        {
            return Ok(token.clone());
        }
        self.refresh_locked(&mut cache).await
    }

    async fn invalidate_and_refresh(&self) -> Result<Zeroizing<String>, ConnectorError> {
        let mut cache = self.cache.lock().await;
        cache.access_token = None;
        cache.expires_at = None;
        self.refresh_locked(&mut cache).await
    }
}

#[derive(Deserialize)]
struct TokenEndpointSuccess {
    access_token: String,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Deserialize)]
struct TokenEndpointError {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

fn build_token_http_client() -> Result<reqwest::Client, ConnectorError> {
    reqwest::Client::builder()
        .timeout(TOKEN_HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| {
            ConnectorError::Permanent(format!("failed to build OAuth HTTP client: {err}"))
        })
}

async fn exchange_authorization_code(
    http: &reqwest::Client,
    config: &GoogleOAuthClientConfig,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
    requested_scopes: GoogleOAuthScopes,
) -> Result<GoogleCalendarOAuthTokens, ConnectorError> {
    let body = {
        let mut form = form_urlencoded::Serializer::new(String::new());
        form.append_pair("grant_type", "authorization_code")
            .append_pair("code", code)
            .append_pair("client_id", config.client_id.trim())
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("code_verifier", code_verifier);
        // Google's /token endpoint requires client_secret for Desktop app OAuth clients even with PKCE.
        if let Some(secret) = non_empty(config.client_secret.clone()) {
            form.append_pair("client_secret", &secret);
        }
        form.finish()
    };

    let payload = post_token_form(http, &config.token_endpoint, body).await?;
    validate_granted_scopes(requested_scopes, payload.scope.as_deref())?;
    let refresh_token = payload
        .refresh_token
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            ConnectorError::Permanent(
                "Google OAuth token response did not include a refresh_token".to_string(),
            )
        })?;
    let expires_in = payload.expires_in.unwrap_or(3600).max(0);
    let expires_at = Utc::now() + chrono::Duration::seconds(expires_in);

    Ok(GoogleCalendarOAuthTokens {
        refresh_token: Zeroizing::new(refresh_token),
        access_token: Zeroizing::new(payload.access_token),
        expires_at,
    })
}

pub fn validate_granted_scopes(
    requested: GoogleOAuthScopes,
    granted_scope_header: Option<&str>,
) -> Result<(), ConnectorError> {
    let Some(granted_raw) = granted_scope_header else {
        return Ok(());
    };
    let has_scope = |target: &str| {
        let normalized_target = target.trim_end_matches('/');
        granted_raw
            .split_whitespace()
            .any(|scope| scope.trim_end_matches('/') == normalized_target)
    };
    let has_mail_scope = has_scope(GOOGLE_GMAIL_MODIFY_SCOPE) || has_scope(GOOGLE_MAIL_OAUTH_SCOPE);
    let missing_mail = requested.includes_mail() && !has_mail_scope;
    let missing_calendar = requested.includes_calendar() && !has_scope(GOOGLE_CALENDAR_OAUTH_SCOPE);
    match (missing_mail, missing_calendar) {
        (false, false) => Ok(()),
        (true, true) => Err(ConnectorError::AuthRevoked(
            "Google sign-in did not grant Gmail or Google Calendar access. Check both permissions and try again."
                .to_string(),
        )),
        (true, false) => Err(ConnectorError::AuthRevoked(
            "Google sign-in did not grant Gmail access. Check the Gmail permission and try again."
                .to_string(),
        )),
        (false, true) => Err(ConnectorError::AuthRevoked(
            "Google sign-in did not grant Google Calendar access. Check the Google Calendar permission and try again."
                .to_string(),
        )),
    }
}

async fn refresh_access_token(
    http: &reqwest::Client,
    config: &GoogleOAuthClientConfig,
    refresh_token: &str,
) -> Result<(Zeroizing<String>, DateTime<Utc>), ConnectorError> {
    let body = {
        let mut form = form_urlencoded::Serializer::new(String::new());
        form.append_pair("grant_type", "refresh_token")
            .append_pair("refresh_token", refresh_token)
            .append_pair("client_id", config.client_id.trim());
        if let Some(secret) = non_empty(config.client_secret.clone()) {
            form.append_pair("client_secret", &secret);
        }
        form.finish()
    };

    let payload = post_token_form(http, &config.token_endpoint, body).await?;
    let expires_in = payload.expires_in.unwrap_or(3600).max(0);
    let expires_at = Utc::now() + chrono::Duration::seconds(expires_in);

    Ok((Zeroizing::new(payload.access_token), expires_at))
}

async fn post_token_form(
    http: &reqwest::Client,
    token_endpoint: &str,
    encoded_body: String,
) -> Result<TokenEndpointSuccess, ConnectorError> {
    let response = http
        .post(token_endpoint)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(encoded_body)
        .send()
        .await
        .map_err(|err| ConnectorError::Transient(format!("OAuth token request failed: {err}")))?;

    let status = response.status();
    let body = response.bytes().await.map_err(|err| {
        ConnectorError::Transient(format!("OAuth token response read failed: {err}"))
    })?;

    if status.is_success() {
        return serde_json::from_slice(&body).map_err(|err| {
            ConnectorError::Permanent(format!("invalid OAuth token response JSON: {err}"))
        });
    }

    if let Ok(oauth_err) = serde_json::from_slice::<TokenEndpointError>(&body) {
        let detail = oauth_err
            .error_description
            .as_deref()
            .filter(|desc| !desc.is_empty())
            .map(|desc| format!("{}: {desc}", oauth_err.error))
            .unwrap_or_else(|| oauth_err.error.clone());

        if matches!(status.as_u16(), 400 | 401)
            && matches!(
                oauth_err.error.as_str(),
                "invalid_grant" | "unauthorized_client"
            )
        {
            return Err(ConnectorError::AuthRevoked(format!(
                "Google Calendar OAuth token rejected ({detail})"
            )));
        }

        if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ConnectorError::Transient(format!(
                "Google Calendar OAuth endpoint HTTP {status} ({detail})"
            )));
        }

        return Err(ConnectorError::Permanent(format!(
            "Google Calendar OAuth endpoint HTTP {status} ({detail})"
        )));
    }

    if status.is_server_error()
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
    {
        return Err(ConnectorError::Transient(format!(
            "Google Calendar OAuth endpoint returned HTTP {status}"
        )));
    }

    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(ConnectorError::AuthRevoked(
            "Google Calendar OAuth endpoint returned HTTP 401".to_string(),
        ));
    }

    Err(ConnectorError::Permanent(format!(
        "Google Calendar OAuth endpoint returned HTTP {status}"
    )))
}

async fn read_http_request_target(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];

    let read_result = timeout(CALLBACK_READ_TIMEOUT, async {
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..n]);
            if buffer.windows(4).any(|w| w == b"\r\n\r\n")
                || buffer.len() >= MAX_CALLBACK_REQUEST_BYTES
            {
                break;
            }
        }
        Some(())
    })
    .await;

    read_result.ok()??;
    let head = std::str::from_utf8(&buffer).ok()?;
    let request_line = head.lines().next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    if method != "GET" {
        return None;
    }
    Some(target.to_string())
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: impl AsRef<str>,
) {
    let body = body.as_ref();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

fn callback_html(title: &str, message: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>{title}</title><style>body{{font-family:-apple-system,BlinkMacSystemFont,sans-serif;margin:48px auto;max-width:460px;padding:0 20px;color:#111;line-height:1.5}}h1{{font-size:20px;margin:0 0 8px}}p{{font-size:14px;color:#555;margin:0}}</style></head><body><h1>{title}</h1><p>{message}</p></body></html>"
    )
}

fn random_base64url(byte_len: usize) -> Result<String, ConnectorError> {
    let mut bytes = vec![0u8; byte_len];
    aws_lc_rs::rand::fill(&mut bytes).map_err(|_| {
        ConnectorError::Permanent("system random generator failed during OAuth PKCE".to_string())
    })?;
    Ok(URL_SAFE_NO_PAD.encode(&bytes))
}

pub fn pkce_s256_challenge(code_verifier: &str) -> String {
    let digest = Sha256::digest(code_verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn percent_encode_path_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let is_unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if is_unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn parse_dotenv_file(path: &Path) -> Option<HashMap<String, String>> {
    let raw = fs::read_to_string(path).ok()?;
    let mut vars = HashMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let trimmed = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let mut value = value.trim();
        if (value.starts_with('"') && value.ends_with('"') && value.len() >= 2)
            || (value.starts_with('\'') && value.ends_with('\'') && value.len() >= 2)
        {
            value = &value[1..value.len() - 1];
        }
        if !key.is_empty() {
            vars.insert(key.to_string(), value.to_string());
        }
    }
    Some(vars)
}

use std::collections::HashMap;
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use pigeon_core::model::GoogleSignInServices;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use url::{Url, form_urlencoded};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::driver::ConnectorError;
use crate::google_cal_oauth::BearerTokenProvider;

pub const MICROSOFT_OAUTH_AUTH_ENDPOINT: &str =
    "https://login.microsoftonline.com/common/oauth2/v2.0/authorize";
pub const MICROSOFT_OAUTH_TOKEN_ENDPOINT: &str =
    "https://login.microsoftonline.com/common/oauth2/v2.0/token";
pub const MICROSOFT_GRAPH_BASE_URL: &str = "https://graph.microsoft.com/v1.0";
pub const MICROSOFT_MAIL_READWRITE_SCOPE: &str = "Mail.ReadWrite";
pub const MICROSOFT_MAIL_SEND_SCOPE: &str = "Mail.Send";
pub const MICROSOFT_CALENDARS_READWRITE_SCOPE: &str = "Calendars.ReadWrite";
pub const MICROSOFT_IMAP_IDLE_SCOPE: &str =
    "https://outlook.office.com/IMAP.AccessAsUser.All offline_access";
pub const MICROSOFT_CLIENT_ID_ENV: &str = "PIGEON_MICROSOFT_CLIENT_ID";
pub const MICROSOFT_CLIENT_SECRET_ENV: &str = "PIGEON_MICROSOFT_CLIENT_SECRET";

const REFRESH_LEEWAY_SECS: i64 = 60;
const MAX_CALLBACK_REQUEST_BYTES: usize = 16 * 1024;
const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(5);
const TOKEN_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const DUAL_STACK_BIND_ATTEMPTS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MicrosoftOAuthScopes {
    #[default]
    MailAndCalendar,
    MailOnly,
    CalendarOnly,
}

impl MicrosoftOAuthScopes {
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
                "openid profile email offline_access User.Read Mail.ReadWrite Mail.Send Calendars.ReadWrite"
            }
            Self::MailOnly => {
                "openid profile email offline_access User.Read Mail.ReadWrite Mail.Send"
            }
            Self::CalendarOnly => {
                "openid profile email offline_access User.Read Calendars.ReadWrite"
            }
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
pub struct MicrosoftUserInfo {
    pub email: String,
    pub display_name: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct MicrosoftOAuthClientConfig {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub auth_endpoint: String,
    pub token_endpoint: String,
    pub graph_base_url: String,
}

impl MicrosoftOAuthClientConfig {
    pub fn new(client_id: impl Into<String>, client_secret: Option<String>) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: non_empty(client_secret),
            auth_endpoint: MICROSOFT_OAUTH_AUTH_ENDPOINT.to_string(),
            token_endpoint: MICROSOFT_OAUTH_TOKEN_ENDPOINT.to_string(),
            graph_base_url: MICROSOFT_GRAPH_BASE_URL.to_string(),
        }
    }
}

impl fmt::Debug for MicrosoftOAuthClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MicrosoftOAuthClientConfig")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("auth_endpoint", &self.auth_endpoint)
            .field("token_endpoint", &self.token_endpoint)
            .field("graph_base_url", &self.graph_base_url)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct MicrosoftOAuthTokens {
    pub refresh_token: Zeroizing<String>,
    pub access_token: Zeroizing<String>,
    pub expires_at: DateTime<Utc>,
}

impl fmt::Debug for MicrosoftOAuthTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MicrosoftOAuthTokens")
            .field("refresh_token", &"[REDACTED]")
            .field("access_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct MicrosoftOAuthCredentials {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub refresh_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[zeroize(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub mail_enabled: bool,
    #[serde(default)]
    pub calendar_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph_base_url: Option<String>,
}

impl MicrosoftOAuthCredentials {
    pub fn services(&self) -> GoogleSignInServices {
        GoogleSignInServices {
            mail: self.mail_enabled,
            calendar: self.calendar_enabled,
        }
    }

    pub fn client_config(&self) -> MicrosoftOAuthClientConfig {
        let mut config =
            MicrosoftOAuthClientConfig::new(self.client_id.clone(), self.client_secret.clone());
        if let Some(endpoint) = non_empty(self.token_endpoint.clone()) {
            config.token_endpoint = endpoint;
        }
        if let Some(base_url) = non_empty(self.graph_base_url.clone()) {
            config.graph_base_url = base_url;
        }
        config
    }
}

impl fmt::Debug for MicrosoftOAuthCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MicrosoftOAuthCredentials")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("refresh_token", &"[REDACTED]")
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_at", &self.expires_at)
            .field("mail_enabled", &self.mail_enabled)
            .field("calendar_enabled", &self.calendar_enabled)
            .field("token_endpoint", &self.token_endpoint)
            .field("graph_base_url", &self.graph_base_url)
            .finish()
    }
}

pub fn resolve_microsoft_oauth_client(
    override_config: Option<MicrosoftOAuthClientConfig>,
) -> Option<MicrosoftOAuthClientConfig> {
    let dotenv_paths = pigeon_core::dotenv::default_dotenv_paths();
    resolve_microsoft_oauth_client_with_dotenv_paths(override_config, &dotenv_paths)
}

pub fn resolve_microsoft_oauth_client_with_dotenv(
    override_config: Option<MicrosoftOAuthClientConfig>,
    dotenv_path: &Path,
) -> Option<MicrosoftOAuthClientConfig> {
    resolve_microsoft_oauth_client_with_dotenv_paths(override_config, &[dotenv_path.to_path_buf()])
}

pub fn resolve_microsoft_oauth_client_with_dotenv_paths(
    override_config: Option<MicrosoftOAuthClientConfig>,
    dotenv_paths: &[PathBuf],
) -> Option<MicrosoftOAuthClientConfig> {
    if let Some(config) = normalize_override_config(override_config) {
        return Some(config);
    }

    if let Some(config) = resolve_microsoft_oauth_from_lookup(|key| std::env::var(key).ok()) {
        return Some(config);
    }

    for dotenv_path in dotenv_paths {
        if let Some(dotenv) = parse_dotenv_map(dotenv_path)
            && let Some(config) =
                resolve_microsoft_oauth_from_lookup(|key| dotenv.get(key).cloned())
        {
            return Some(config);
        }
    }

    resolve_microsoft_oauth_from_compiled_defaults()
}

pub fn resolve_microsoft_oauth_client_from_lookup(
    override_config: Option<MicrosoftOAuthClientConfig>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<MicrosoftOAuthClientConfig> {
    if let Some(config) = normalize_override_config(override_config) {
        return Some(config);
    }
    resolve_microsoft_oauth_from_lookup(lookup)
        .or_else(resolve_microsoft_oauth_from_compiled_defaults)
}

fn normalize_override_config(
    override_config: Option<MicrosoftOAuthClientConfig>,
) -> Option<MicrosoftOAuthClientConfig> {
    let config = override_config?;
    let client_id = config.client_id.trim();
    if client_id.is_empty() {
        return None;
    }
    Some(MicrosoftOAuthClientConfig {
        client_id: client_id.to_string(),
        client_secret: non_empty(config.client_secret),
        auth_endpoint: config.auth_endpoint,
        token_endpoint: config.token_endpoint,
        graph_base_url: config.graph_base_url,
    })
}

fn resolve_microsoft_oauth_from_lookup(
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<MicrosoftOAuthClientConfig> {
    let client_id = non_empty(lookup(MICROSOFT_CLIENT_ID_ENV))?;
    let client_secret = non_empty(lookup(MICROSOFT_CLIENT_SECRET_ENV));
    Some(MicrosoftOAuthClientConfig::new(client_id, client_secret))
}

fn resolve_microsoft_oauth_from_compiled_defaults() -> Option<MicrosoftOAuthClientConfig> {
    let client_id = non_empty(option_env!("PIGEON_MICROSOFT_CLIENT_ID").map(ToString::to_string))?;
    let client_secret =
        non_empty(option_env!("PIGEON_MICROSOFT_CLIENT_SECRET").map(ToString::to_string));
    Some(MicrosoftOAuthClientConfig::new(client_id, client_secret))
}

pub async fn fetch_microsoft_userinfo(
    access_token: &str,
) -> Result<MicrosoftUserInfo, ConnectorError> {
    fetch_microsoft_userinfo_from(MICROSOFT_GRAPH_BASE_URL, access_token).await
}

pub async fn fetch_microsoft_userinfo_from(
    graph_base_url: &str,
    access_token: &str,
) -> Result<MicrosoftUserInfo, ConnectorError> {
    #[derive(Deserialize)]
    struct MePayload {
        mail: Option<String>,
        #[serde(rename = "userPrincipalName")]
        user_principal_name: Option<String>,
        #[serde(rename = "displayName")]
        display_name: Option<String>,
    }

    let endpoint = format!("{}/me", graph_base_url.trim().trim_end_matches('/'));
    let http = build_token_http_client()?;
    let response = http
        .get(&endpoint)
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|err| {
            ConnectorError::Transient(format!("Microsoft Graph /me request failed: {err}"))
        })?;

    let status = response.status();
    let body = response.bytes().await.map_err(|err| {
        ConnectorError::Transient(format!("Microsoft Graph /me response read failed: {err}"))
    })?;

    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(ConnectorError::AuthRevoked(
            "Microsoft Graph /me endpoint returned HTTP 401".to_string(),
        ));
    }
    if status.is_server_error()
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
    {
        return Err(ConnectorError::Transient(format!(
            "Microsoft Graph /me endpoint returned HTTP {status}"
        )));
    }
    if !status.is_success() {
        return Err(ConnectorError::Permanent(format!(
            "Microsoft Graph /me endpoint returned HTTP {status}"
        )));
    }

    let payload: MePayload = serde_json::from_slice(&body).map_err(|err| {
        ConnectorError::Permanent(format!("invalid Microsoft Graph /me JSON: {err}"))
    })?;
    let email = non_empty(payload.mail)
        .or_else(|| non_empty(payload.user_principal_name))
        .ok_or_else(|| {
            ConnectorError::Permanent(
                "Microsoft Graph /me response did not include mail or userPrincipalName"
                    .to_string(),
            )
        })?;
    Ok(MicrosoftUserInfo {
        email,
        display_name: non_empty(payload.display_name),
    })
}

pub struct MicrosoftPendingLoopbackFlow {
    config: MicrosoftOAuthClientConfig,
    v4_listener: TcpListener,
    v6_listener: Option<TcpListener>,
    port: u16,
    redirect_uri: String,
    code_verifier: Zeroizing<String>,
    state: String,
    scopes: MicrosoftOAuthScopes,
}

impl MicrosoftPendingLoopbackFlow {
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn has_ipv6_listener(&self) -> bool {
        self.v6_listener.is_some()
    }

    pub async fn wait_and_exchange(
        self,
        cancel: CancellationToken,
        wait_timeout: Duration,
    ) -> Result<MicrosoftOAuthTokens, ConnectorError> {
        let code = timeout(wait_timeout, self.wait_for_callback_code(&cancel))
            .await
            .map_err(|_| ConnectorError::Transient("Microsoft sign-in timed out".to_string()))??;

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

    async fn accept_next(&self) -> Result<TcpStream, ConnectorError> {
        match &self.v6_listener {
            Some(v6) => {
                tokio::select! {
                    accepted = self.v4_listener.accept() => {
                        accepted.map(|(stream, _)| stream).map_err(|err| {
                            ConnectorError::Transient(format!(
                                "Microsoft IPv4 loopback listener failed: {err}"
                            ))
                        })
                    }
                    accepted = v6.accept() => {
                        accepted.map(|(stream, _)| stream).map_err(|err| {
                            ConnectorError::Transient(format!(
                                "Microsoft IPv6 loopback listener failed: {err}"
                            ))
                        })
                    }
                }
            }
            None => self
                .v4_listener
                .accept()
                .await
                .map(|(stream, _)| stream)
                .map_err(|err| {
                    ConnectorError::Transient(format!("Microsoft loopback listener failed: {err}"))
                }),
        }
    }

    async fn wait_for_callback_code(
        &self,
        cancel: &CancellationToken,
    ) -> Result<String, ConnectorError> {
        loop {
            let mut stream = tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(ConnectorError::Permanent("Microsoft sign-in cancelled".to_string()));
                }
                accepted = self.accept_next() => accepted?,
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

            let Ok(parsed_url) = Url::parse(&format!("http://localhost{request_target}")) else {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    "Malformed callback URL.",
                )
                .await;
                continue;
            };

            if parsed_url.path() != "/" && !parsed_url.path().is_empty() {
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

            // RFC 8252 / OAuth CSRF guard: validate state before inspecting error or code params.
            let received_state = query.get("state").map(String::as_str);
            if received_state != Some(self.state.as_str()) {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/html; charset=utf-8",
                    callback_html("Sign-in didn't finish", "Return to Pigeon and try again."),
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
                        "Microsoft sign-in not completed",
                        "You can close this tab and return to Pigeon.",
                    ),
                )
                .await;
                if error == "access_denied" {
                    return Err(ConnectorError::AuthRevoked(format!(
                        "Microsoft authorization denied: {detail}"
                    )));
                }
                return Err(ConnectorError::Permanent(format!(
                    "Microsoft authorization failed: {detail}"
                )));
            }

            let Some(code) = query.get("code").filter(|value| !value.is_empty()) else {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/html; charset=utf-8",
                    callback_html("Sign-in didn't finish", "Return to Pigeon and try again."),
                )
                .await;
                continue;
            };

            write_http_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                callback_html(
                    "Signed in to Microsoft",
                    "You can close this tab and return to Pigeon.",
                ),
            )
            .await;

            return Ok(code.clone());
        }
    }
}

async fn bind_dual_stack_localhost()
-> Result<(TcpListener, Option<TcpListener>, u16), ConnectorError> {
    // macOS resolves `localhost` to both `::1` and `127.0.0.1` and browsers try `::1` first.
    for _ in 0..DUAL_STACK_BIND_ATTEMPTS {
        let v4 = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|err| {
            ConnectorError::Transient(format!(
                "failed to bind Microsoft loopback OAuth listener: {err}"
            ))
        })?;
        let port = v4
            .local_addr()
            .map_err(|err| {
                ConnectorError::Transient(format!(
                    "failed to inspect Microsoft loopback listener address: {err}"
                ))
            })?
            .port();

        match TcpListener::bind(("::1", port)).await {
            Ok(v6) => return Ok((v4, Some(v6), port)),
            Err(err) if err.kind() == ErrorKind::AddrInUse => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::AddrNotAvailable
                        | ErrorKind::Unsupported
                        | ErrorKind::PermissionDenied
                ) =>
            {
                return Ok((v4, None, port));
            }
            Err(_) => return Ok((v4, None, port)),
        }
    }

    let v4 = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|err| {
        ConnectorError::Transient(format!(
            "failed to bind Microsoft loopback OAuth listener: {err}"
        ))
    })?;
    let port = v4
        .local_addr()
        .map_err(|err| {
            ConnectorError::Transient(format!(
                "failed to inspect Microsoft loopback listener address: {err}"
            ))
        })?
        .port();
    Ok((v4, None, port))
}

pub async fn start_microsoft_loopback_flow(
    config: MicrosoftOAuthClientConfig,
    login_hint: Option<&str>,
    scopes: MicrosoftOAuthScopes,
) -> Result<(String, MicrosoftPendingLoopbackFlow), ConnectorError> {
    if config.client_id.trim().is_empty() {
        return Err(ConnectorError::Permanent(
            "Microsoft OAuth client_id is empty".to_string(),
        ));
    }

    let (v4_listener, v6_listener, port) = bind_dual_stack_localhost().await?;
    let redirect_uri = format!("http://localhost:{port}");

    let code_verifier = Zeroizing::new(random_base64url(32)?);
    let code_challenge = pkce_s256_challenge(&code_verifier);
    let state = random_base64url(16)?;

    let mut authorize_url = Url::parse(&config.auth_endpoint).map_err(|err| {
        ConnectorError::Permanent(format!(
            "invalid Microsoft OAuth authorization endpoint '{}': {err}",
            config.auth_endpoint
        ))
    })?;

    {
        let mut pairs = authorize_url.query_pairs_mut();
        pairs.append_pair("client_id", config.client_id.trim());
        pairs.append_pair("redirect_uri", &redirect_uri);
        pairs.append_pair("response_type", "code");
        pairs.append_pair("response_mode", "query");
        pairs.append_pair("scope", scopes.as_scope_param());
        pairs.append_pair("code_challenge", &code_challenge);
        pairs.append_pair("code_challenge_method", "S256");
        pairs.append_pair("state", &state);
        pairs.append_pair("prompt", "select_account");
        if let Some(hint) = login_hint.map(str::trim).filter(|hint| !hint.is_empty()) {
            pairs.append_pair("login_hint", hint);
        }
    }

    Ok((
        authorize_url.to_string(),
        MicrosoftPendingLoopbackFlow {
            config,
            v4_listener,
            v6_listener,
            port,
            redirect_uri,
            code_verifier,
            state,
            scopes,
        },
    ))
}

pub type TokenRefreshCallback = Arc<dyn Fn(&MicrosoftOAuthTokens) + Send + Sync>;

struct SharedMicrosoftTokens {
    refresh_token: Zeroizing<String>,
    graph_access_token: Option<Zeroizing<String>>,
    graph_expires_at: Option<DateTime<Utc>>,
    imap_access_token: Option<Zeroizing<String>>,
    imap_expires_at: Option<DateTime<Utc>>,
}

pub struct MicrosoftOAuthTokenSource {
    config: MicrosoftOAuthClientConfig,
    scopes: Option<MicrosoftOAuthScopes>,
    http: reqwest::Client,
    cache: Arc<Mutex<SharedMicrosoftTokens>>,
    on_refresh: Option<TokenRefreshCallback>,
}

impl MicrosoftOAuthTokenSource {
    pub fn new(
        config: MicrosoftOAuthClientConfig,
        refresh_token: impl Into<String>,
        initial_access_token: Option<String>,
        initial_expires_at: Option<DateTime<Utc>>,
    ) -> Result<Self, ConnectorError> {
        let refresh_token = Zeroizing::new(refresh_token.into());
        if refresh_token.trim().is_empty() {
            return Err(ConnectorError::AuthRevoked(
                "Microsoft OAuth refresh token is empty".to_string(),
            ));
        }
        Ok(Self {
            config,
            scopes: None,
            http: build_token_http_client()?,
            cache: Arc::new(Mutex::new(SharedMicrosoftTokens {
                refresh_token,
                graph_access_token: non_empty(initial_access_token).map(Zeroizing::new),
                graph_expires_at: initial_expires_at,
                imap_access_token: None,
                imap_expires_at: None,
            })),
            on_refresh: None,
        })
    }

    pub fn from_tokens(
        config: MicrosoftOAuthClientConfig,
        tokens: &MicrosoftOAuthTokens,
    ) -> Result<Self, ConnectorError> {
        Self::new(
            config,
            tokens.refresh_token.as_str(),
            Some(tokens.access_token.to_string()),
            Some(tokens.expires_at),
        )
    }

    pub fn with_scopes(mut self, scopes: MicrosoftOAuthScopes) -> Self {
        self.scopes = Some(scopes);
        self
    }

    pub fn with_refresh_callback(mut self, callback: TokenRefreshCallback) -> Self {
        self.on_refresh = Some(callback);
        self
    }

    pub fn imap_idle_token_source(&self) -> MicrosoftImapIdleTokenSource {
        MicrosoftImapIdleTokenSource {
            config: self.config.clone(),
            http: self.http.clone(),
            cache: Arc::clone(&self.cache),
            on_refresh: self.on_refresh.clone(),
        }
    }

    pub async fn current_refresh_token(&self) -> Zeroizing<String> {
        self.cache.lock().await.refresh_token.clone()
    }

    pub async fn cached_access_token(&self) -> Option<(Zeroizing<String>, DateTime<Utc>)> {
        let guard = self.cache.lock().await;
        guard.graph_access_token.clone().zip(guard.graph_expires_at)
    }

    async fn refresh_locked(
        &self,
        cache: &mut SharedMicrosoftTokens,
    ) -> Result<Zeroizing<String>, ConnectorError> {
        let scope_param = self.scopes.map(MicrosoftOAuthScopes::as_scope_param);
        let refreshed =
            refresh_access_token(&self.http, &self.config, &cache.refresh_token, scope_param)
                .await?;
        cache.graph_access_token = Some(refreshed.access_token.clone());
        cache.graph_expires_at = Some(refreshed.expires_at);
        if let Some(rotated) = refreshed.rotated_refresh_token {
            cache.refresh_token = rotated;
        }
        let snapshot = MicrosoftOAuthTokens {
            refresh_token: cache.refresh_token.clone(),
            access_token: refreshed.access_token.clone(),
            expires_at: refreshed.expires_at,
        };
        if let Some(callback) = &self.on_refresh {
            callback(&snapshot);
        }
        Ok(refreshed.access_token)
    }
}

#[async_trait]
impl BearerTokenProvider for MicrosoftOAuthTokenSource {
    async fn bearer_token(&self) -> Result<Zeroizing<String>, ConnectorError> {
        let mut cache = self.cache.lock().await;
        let fresh_cutoff = Utc::now() + chrono::Duration::seconds(REFRESH_LEEWAY_SECS);
        if let (Some(token), Some(expires_at)) = (&cache.graph_access_token, cache.graph_expires_at)
            && expires_at > fresh_cutoff
        {
            return Ok(token.clone());
        }
        self.refresh_locked(&mut cache).await
    }

    async fn invalidate_and_refresh(&self) -> Result<Zeroizing<String>, ConnectorError> {
        let mut cache = self.cache.lock().await;
        cache.graph_access_token = None;
        cache.graph_expires_at = None;
        self.refresh_locked(&mut cache).await
    }
}

pub struct MicrosoftImapIdleTokenSource {
    config: MicrosoftOAuthClientConfig,
    http: reqwest::Client,
    cache: Arc<Mutex<SharedMicrosoftTokens>>,
    on_refresh: Option<TokenRefreshCallback>,
}

impl MicrosoftImapIdleTokenSource {
    async fn refresh_imap_locked(
        &self,
        cache: &mut SharedMicrosoftTokens,
    ) -> Result<Zeroizing<String>, ConnectorError> {
        let refreshed = match refresh_access_token(
            &self.http,
            &self.config,
            &cache.refresh_token,
            Some(MICROSOFT_IMAP_IDLE_SCOPE),
        )
        .await
        {
            Ok(tokens) => tokens,
            Err(err) if err.is_transient() => return Err(err),
            Err(err) => {
                // Opportunistic Exchange IMAP scope rejection must never revoke Graph auth.
                return Err(ConnectorError::Permanent(format!(
                    "Microsoft IMAP IDLE token unavailable: {}",
                    err.detail()
                )));
            }
        };

        cache.imap_access_token = Some(refreshed.access_token.clone());
        cache.imap_expires_at = Some(refreshed.expires_at);
        if let Some(rotated) = refreshed.rotated_refresh_token {
            cache.refresh_token = rotated;
            if let Some(callback) = &self.on_refresh {
                let snapshot = MicrosoftOAuthTokens {
                    refresh_token: cache.refresh_token.clone(),
                    access_token: cache
                        .graph_access_token
                        .clone()
                        .unwrap_or_else(|| Zeroizing::new(String::new())),
                    expires_at: cache.graph_expires_at.unwrap_or_else(Utc::now),
                };
                callback(&snapshot);
            }
        }
        Ok(refreshed.access_token)
    }
}

#[async_trait]
impl BearerTokenProvider for MicrosoftImapIdleTokenSource {
    async fn bearer_token(&self) -> Result<Zeroizing<String>, ConnectorError> {
        let mut cache = self.cache.lock().await;
        let fresh_cutoff = Utc::now() + chrono::Duration::seconds(REFRESH_LEEWAY_SECS);
        if let (Some(token), Some(expires_at)) = (&cache.imap_access_token, cache.imap_expires_at)
            && expires_at > fresh_cutoff
        {
            return Ok(token.clone());
        }
        self.refresh_imap_locked(&mut cache).await
    }

    async fn invalidate_and_refresh(&self) -> Result<Zeroizing<String>, ConnectorError> {
        let mut cache = self.cache.lock().await;
        cache.imap_access_token = None;
        cache.imap_expires_at = None;
        self.refresh_imap_locked(&mut cache).await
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

struct RefreshedTokens {
    access_token: Zeroizing<String>,
    expires_at: DateTime<Utc>,
    rotated_refresh_token: Option<Zeroizing<String>>,
}

fn build_token_http_client() -> Result<reqwest::Client, ConnectorError> {
    reqwest::Client::builder()
        .timeout(TOKEN_HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| {
            ConnectorError::Permanent(format!(
                "failed to build Microsoft OAuth HTTP client: {err}"
            ))
        })
}

async fn exchange_authorization_code(
    http: &reqwest::Client,
    config: &MicrosoftOAuthClientConfig,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
    requested_scopes: MicrosoftOAuthScopes,
) -> Result<MicrosoftOAuthTokens, ConnectorError> {
    let body = {
        let mut form = form_urlencoded::Serializer::new(String::new());
        form.append_pair("grant_type", "authorization_code")
            .append_pair("code", code)
            .append_pair("client_id", config.client_id.trim())
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("code_verifier", code_verifier)
            .append_pair("scope", requested_scopes.as_scope_param());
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
                "Microsoft OAuth token response did not include a refresh_token".to_string(),
            )
        })?;
    let expires_in = payload.expires_in.unwrap_or(3600).clamp(0, 86_400 * 365);
    let expires_at = Utc::now() + chrono::Duration::seconds(expires_in);

    Ok(MicrosoftOAuthTokens {
        refresh_token: Zeroizing::new(refresh_token),
        access_token: Zeroizing::new(payload.access_token),
        expires_at,
    })
}

fn validate_granted_scopes(
    requested: MicrosoftOAuthScopes,
    granted_scope_header: Option<&str>,
) -> Result<(), ConnectorError> {
    let Some(granted_raw) = granted_scope_header else {
        return Ok(());
    };
    let has_scope = |target: &str| {
        granted_raw.split_whitespace().any(|scope| {
            let normalized = scope
                .strip_prefix("https://graph.microsoft.com/")
                .unwrap_or(scope);
            normalized.eq_ignore_ascii_case(target)
        })
    };
    let missing_mail = requested.includes_mail() && !has_scope(MICROSOFT_MAIL_READWRITE_SCOPE);
    let missing_calendar =
        requested.includes_calendar() && !has_scope(MICROSOFT_CALENDARS_READWRITE_SCOPE);
    match (missing_mail, missing_calendar) {
        (false, false) => Ok(()),
        (true, true) => Err(ConnectorError::AuthRevoked(
            "Microsoft sign-in did not grant Mail or Calendar access. Allow both permissions and try again."
                .to_string(),
        )),
        (true, false) => Err(ConnectorError::AuthRevoked(
            "Microsoft sign-in did not grant Mail access. Allow Mail permissions and try again."
                .to_string(),
        )),
        (false, true) => Err(ConnectorError::AuthRevoked(
            "Microsoft sign-in did not grant Calendar access. Allow Calendar permissions and try again."
                .to_string(),
        )),
    }
}

async fn refresh_access_token(
    http: &reqwest::Client,
    config: &MicrosoftOAuthClientConfig,
    refresh_token: &str,
    scope: Option<&str>,
) -> Result<RefreshedTokens, ConnectorError> {
    let body = {
        let mut form = form_urlencoded::Serializer::new(String::new());
        form.append_pair("grant_type", "refresh_token")
            .append_pair("refresh_token", refresh_token)
            .append_pair("client_id", config.client_id.trim());
        if let Some(scope) = scope {
            form.append_pair("scope", scope);
        }
        if let Some(secret) = non_empty(config.client_secret.clone()) {
            form.append_pair("client_secret", &secret);
        }
        form.finish()
    };

    let payload = post_token_form(http, &config.token_endpoint, body).await?;
    let expires_in = payload.expires_in.unwrap_or(3600).clamp(0, 86_400 * 365);
    let expires_at = Utc::now() + chrono::Duration::seconds(expires_in);
    let rotated_refresh_token = non_empty(payload.refresh_token).map(Zeroizing::new);

    Ok(RefreshedTokens {
        access_token: Zeroizing::new(payload.access_token),
        expires_at,
        rotated_refresh_token,
    })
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
        .map_err(|err| {
            ConnectorError::Transient(format!("Microsoft OAuth token request failed: {err}"))
        })?;

    let status = response.status();
    let body = response.bytes().await.map_err(|err| {
        ConnectorError::Transient(format!("Microsoft OAuth token response read failed: {err}"))
    })?;

    if status.is_success() {
        return serde_json::from_slice(&body).map_err(|err| {
            ConnectorError::Permanent(format!(
                "invalid Microsoft OAuth token response JSON: {err}"
            ))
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
                "invalid_grant"
                    | "unauthorized_client"
                    | "interaction_required"
                    | "consent_required"
            )
        {
            return Err(ConnectorError::AuthRevoked(format!(
                "Microsoft OAuth token rejected ({detail})"
            )));
        }

        if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ConnectorError::Transient(format!(
                "Microsoft OAuth endpoint HTTP {status} ({detail})"
            )));
        }

        return Err(ConnectorError::Permanent(format!(
            "Microsoft OAuth endpoint HTTP {status} ({detail})"
        )));
    }

    if status.is_server_error()
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
    {
        return Err(ConnectorError::Transient(format!(
            "Microsoft OAuth endpoint returned HTTP {status}"
        )));
    }

    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(ConnectorError::AuthRevoked(
            "Microsoft OAuth endpoint returned HTTP 401".to_string(),
        ));
    }

    Err(ConnectorError::Permanent(format!(
        "Microsoft OAuth endpoint returned HTTP {status}"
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
        ConnectorError::Permanent(
            "system random generator failed during Microsoft OAuth PKCE".to_string(),
        )
    })?;
    Ok(URL_SAFE_NO_PAD.encode(&bytes))
}

pub fn pkce_s256_challenge(code_verifier: &str) -> String {
    let digest = Sha256::digest(code_verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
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

fn parse_dotenv_map(path: &Path) -> Option<HashMap<String, String>> {
    let pairs = pigeon_core::dotenv::read_dotenv_file(path).ok()??;
    let mut vars = HashMap::new();
    for (key, value) in pairs {
        vars.insert(key, value);
    }
    Some(vars)
}

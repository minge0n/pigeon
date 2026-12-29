pub mod calendar;
pub mod driver;
pub mod mail;
pub mod oauth;

use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{
    AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER,
};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use url::Url;

use crate::driver::ConnectorError;
use crate::google_cal_oauth::BearerTokenProvider;

pub use calendar::{MicrosoftGraphCalendarConfig, MicrosoftGraphCalendarConnector};
pub use driver::{MicrosoftGraphMailConfig, MicrosoftGraphMailDriver};
pub use oauth::{
    MICROSOFT_CLIENT_ID_ENV, MICROSOFT_CLIENT_SECRET_ENV, MICROSOFT_GRAPH_BASE_URL,
    MICROSOFT_IMAP_IDLE_SCOPE, MICROSOFT_OAUTH_AUTH_ENDPOINT, MICROSOFT_OAUTH_TOKEN_ENDPOINT,
    MicrosoftImapIdleTokenSource, MicrosoftOAuthClientConfig, MicrosoftOAuthCredentials,
    MicrosoftOAuthScopes, MicrosoftOAuthTokenSource, MicrosoftOAuthTokens,
    MicrosoftPendingLoopbackFlow, MicrosoftUserInfo, fetch_microsoft_userinfo,
    fetch_microsoft_userinfo_from, resolve_microsoft_oauth_client,
    resolve_microsoft_oauth_client_from_lookup, resolve_microsoft_oauth_client_with_dotenv,
    resolve_microsoft_oauth_client_with_dotenv_paths, start_microsoft_loopback_flow,
};

const GRAPH_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const GRAPH_READ_TIMEOUT: Duration = Duration::from_secs(90);
const DEFAULT_MAX_INLINE_RETRY_WAIT: Duration = Duration::from_secs(2);
const DEFAULT_RATE_LIMIT_RETRY_MS: u64 = 5_000;

#[derive(Debug, Deserialize)]
struct GraphErrorEnvelope {
    error: Option<GraphErrorBody>,
}

#[derive(Debug, Deserialize)]
struct GraphErrorBody {
    code: Option<String>,
    message: Option<String>,
}

pub(crate) enum GraphWriteStatus {
    Applied,
    NotFound(ConnectorError),
}

#[derive(Clone)]
pub(crate) struct GraphHttpClient {
    base_url: String,
    base_origin: Option<(String, Option<String>, Option<u16>)>,
    token_source: Arc<dyn BearerTokenProvider>,
    http: reqwest::Client,
    max_inline_retry_wait: Duration,
}

impl GraphHttpClient {
    pub(crate) fn new(
        base_url: impl Into<String>,
        token_source: Arc<dyn BearerTokenProvider>,
    ) -> Result<Self, ConnectorError> {
        let base_url = base_url.into().trim().trim_end_matches('/').to_string();
        let parsed = Url::parse(&base_url).map_err(|err| {
            ConnectorError::Permanent(format!(
                "invalid Microsoft Graph base URL '{base_url}': {err}"
            ))
        })?;
        let base_origin = Some((
            parsed.scheme().to_ascii_lowercase(),
            parsed.host_str().map(|host| host.to_ascii_lowercase()),
            parsed.port_or_known_default(),
        ));
        let http = reqwest::Client::builder()
            .connect_timeout(GRAPH_CONNECT_TIMEOUT)
            .read_timeout(GRAPH_READ_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| {
                ConnectorError::Permanent(format!(
                    "failed to build Microsoft Graph HTTP client: {err}"
                ))
            })?;
        Ok(Self {
            base_url,
            base_origin,
            token_source,
            http,
            max_inline_retry_wait: DEFAULT_MAX_INLINE_RETRY_WAIT,
        })
    }

    pub(crate) fn with_max_inline_retry_wait(mut self, max_wait: Duration) -> Self {
        self.max_inline_retry_wait = max_wait;
        self
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(crate) fn resolve_url(&self, path_or_url: &str) -> Result<String, ConnectorError> {
        if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
            let parsed = Url::parse(path_or_url).map_err(|err| {
                ConnectorError::Permanent(format!(
                    "invalid Microsoft Graph link '{path_or_url}': {err}"
                ))
            })?;
            let target_origin = (
                parsed.scheme().to_ascii_lowercase(),
                parsed.host_str().map(|host| host.to_ascii_lowercase()),
                parsed.port_or_known_default(),
            );
            if self.base_origin.as_ref() != Some(&target_origin) {
                return Err(ConnectorError::Permanent(
                    "Microsoft Graph pagination link pointed to a different origin".to_string(),
                ));
            }
            return Ok(path_or_url.to_string());
        }
        let path = path_or_url.trim_start_matches('/');
        Ok(format!("{}/{path}", self.base_url))
    }

    pub(crate) async fn get_json<T: DeserializeOwned>(
        &self,
        path_or_url: &str,
        extra_headers: &[(&str, &str)],
    ) -> Result<T, ConnectorError> {
        let (_, bytes) = self
            .send_bytes(Method::GET, path_or_url, extra_headers, None, None)
            .await?;
        serde_json::from_slice(&bytes).map_err(|err| {
            ConnectorError::Permanent(format!("invalid Microsoft Graph JSON response: {err}"))
        })
    }

    pub(crate) async fn get_bytes(
        &self,
        path_or_url: &str,
        extra_headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, ConnectorError> {
        let (_, bytes) = self
            .send_bytes(Method::GET, path_or_url, extra_headers, None, None)
            .await?;
        Ok(bytes)
    }

    pub(crate) async fn get_json_optional<T: DeserializeOwned>(
        &self,
        path_or_url: &str,
        extra_headers: &[(&str, &str)],
    ) -> Result<Option<T>, ConnectorError> {
        match self
            .send_raw_status(Method::GET, path_or_url, extra_headers, None, None)
            .await?
        {
            (StatusCode::NOT_FOUND, _) => Ok(None),
            (status, bytes) if status.is_success() => {
                let parsed = serde_json::from_slice(&bytes).map_err(|err| {
                    ConnectorError::Permanent(format!(
                        "invalid Microsoft Graph JSON response: {err}"
                    ))
                })?;
                Ok(Some(parsed))
            }
            (status, bytes) => Err(classify_graph_error(status, &bytes, None)),
        }
    }

    pub(crate) async fn get_item_exists(
        &self,
        path_or_url: &str,
        extra_headers: &[(&str, &str)],
    ) -> Result<bool, ConnectorError> {
        match self
            .send_raw_status(Method::GET, path_or_url, extra_headers, None, None)
            .await?
        {
            (StatusCode::NOT_FOUND, bytes) => {
                if graph_error_code(&bytes)
                    .is_none_or(|code| code.eq_ignore_ascii_case("ErrorItemNotFound"))
                {
                    Ok(false)
                } else {
                    Err(classify_graph_error(StatusCode::NOT_FOUND, &bytes, None))
                }
            }
            (status, _) if status.is_success() => Ok(true),
            (status, bytes) => Err(classify_graph_error(status, &bytes, None)),
        }
    }

    pub(crate) async fn post_json<B: serde::Serialize, T: DeserializeOwned>(
        &self,
        path_or_url: &str,
        extra_headers: &[(&str, &str)],
        body: &B,
    ) -> Result<T, ConnectorError> {
        let payload = serde_json::to_vec(body).map_err(|err| {
            ConnectorError::Permanent(format!("failed serializing Microsoft Graph payload: {err}"))
        })?;
        let (_, bytes) = self
            .send_bytes(
                Method::POST,
                path_or_url,
                extra_headers,
                Some("application/json"),
                Some(payload),
            )
            .await?;
        serde_json::from_slice(&bytes).map_err(|err| {
            ConnectorError::Permanent(format!("invalid Microsoft Graph JSON response: {err}"))
        })
    }

    pub(crate) async fn post_json_status<B: serde::Serialize>(
        &self,
        path_or_url: &str,
        extra_headers: &[(&str, &str)],
        body: &B,
    ) -> Result<GraphWriteStatus, ConnectorError> {
        let payload = serde_json::to_vec(body).map_err(|err| {
            ConnectorError::Permanent(format!("failed serializing Microsoft Graph payload: {err}"))
        })?;
        match self
            .send_raw_status(
                Method::POST,
                path_or_url,
                extra_headers,
                Some("application/json"),
                Some(payload),
            )
            .await?
        {
            (StatusCode::NOT_FOUND, bytes) => Ok(GraphWriteStatus::NotFound(classify_graph_error(
                StatusCode::NOT_FOUND,
                &bytes,
                None,
            ))),
            (status, _) if status.is_success() => Ok(GraphWriteStatus::Applied),
            (status, bytes) => Err(classify_graph_error(status, &bytes, None)),
        }
    }

    pub(crate) async fn post_json_no_content<B: serde::Serialize>(
        &self,
        path_or_url: &str,
        extra_headers: &[(&str, &str)],
        body: &B,
    ) -> Result<(), ConnectorError> {
        let payload = serde_json::to_vec(body).map_err(|err| {
            ConnectorError::Permanent(format!("failed serializing Microsoft Graph payload: {err}"))
        })?;
        self.send_bytes(
            Method::POST,
            path_or_url,
            extra_headers,
            Some("application/json"),
            Some(payload),
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn post_raw_no_content(
        &self,
        path_or_url: &str,
        extra_headers: &[(&str, &str)],
        content_type: &str,
        body: Vec<u8>,
    ) -> Result<(), ConnectorError> {
        self.send_bytes(
            Method::POST,
            path_or_url,
            extra_headers,
            Some(content_type),
            Some(body),
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn patch_json<B: serde::Serialize, T: DeserializeOwned>(
        &self,
        path_or_url: &str,
        extra_headers: &[(&str, &str)],
        body: &B,
    ) -> Result<T, ConnectorError> {
        let payload = serde_json::to_vec(body).map_err(|err| {
            ConnectorError::Permanent(format!("failed serializing Microsoft Graph payload: {err}"))
        })?;
        let (_, bytes) = self
            .send_bytes(
                Method::PATCH,
                path_or_url,
                extra_headers,
                Some("application/json"),
                Some(payload),
            )
            .await?;
        serde_json::from_slice(&bytes).map_err(|err| {
            ConnectorError::Permanent(format!("invalid Microsoft Graph JSON response: {err}"))
        })
    }

    pub(crate) async fn patch_json_status<B: serde::Serialize>(
        &self,
        path_or_url: &str,
        extra_headers: &[(&str, &str)],
        body: &B,
    ) -> Result<GraphWriteStatus, ConnectorError> {
        let payload = serde_json::to_vec(body).map_err(|err| {
            ConnectorError::Permanent(format!("failed serializing Microsoft Graph payload: {err}"))
        })?;
        match self
            .send_raw_status(
                Method::PATCH,
                path_or_url,
                extra_headers,
                Some("application/json"),
                Some(payload),
            )
            .await?
        {
            (StatusCode::NOT_FOUND, bytes) => Ok(GraphWriteStatus::NotFound(classify_graph_error(
                StatusCode::NOT_FOUND,
                &bytes,
                None,
            ))),
            (status, _) if status.is_success() => Ok(GraphWriteStatus::Applied),
            (status, bytes) => Err(classify_graph_error(status, &bytes, None)),
        }
    }

    pub(crate) async fn delete_allowing_not_found(
        &self,
        path_or_url: &str,
        extra_headers: &[(&str, &str)],
    ) -> Result<(), ConnectorError> {
        let (status, bytes) = self
            .send_raw_status(Method::DELETE, path_or_url, extra_headers, None, None)
            .await?;
        if status.is_success() || status == StatusCode::NOT_FOUND {
            return Ok(());
        }
        Err(classify_graph_error(status, &bytes, None))
    }

    async fn send_bytes(
        &self,
        method: Method,
        path_or_url: &str,
        extra_headers: &[(&str, &str)],
        content_type: Option<&str>,
        body: Option<Vec<u8>>,
    ) -> Result<(StatusCode, Vec<u8>), ConnectorError> {
        let (status, bytes) = self
            .send_raw_status(method, path_or_url, extra_headers, content_type, body)
            .await?;
        if status.is_success() {
            return Ok((status, bytes));
        }
        Err(classify_graph_error(status, &bytes, None))
    }

    async fn send_raw_status(
        &self,
        method: Method,
        path_or_url: &str,
        extra_headers: &[(&str, &str)],
        content_type: Option<&str>,
        body: Option<Vec<u8>>,
    ) -> Result<(StatusCode, Vec<u8>), ConnectorError> {
        let url = self.resolve_url(path_or_url)?;
        let mut token = self.token_source.bearer_token().await?;
        let mut refreshed_auth = false;
        let mut retried_backoff = false;

        loop {
            let mut headers = HeaderMap::new();
            let auth_header = HeaderValue::from_str(&format!("Bearer {}", token.as_str()))
                .map_err(|_| {
                    ConnectorError::AuthRevoked(
                        "Microsoft Graph bearer token contained invalid characters".to_string(),
                    )
                })?;
            headers.insert(AUTHORIZATION, auth_header);
            if let Some(ct) = content_type {
                let value = HeaderValue::from_str(ct).map_err(|err| {
                    ConnectorError::Permanent(format!("invalid Content-Type header '{ct}': {err}"))
                })?;
                headers.insert(CONTENT_TYPE, value);
            }
            for (name, value) in extra_headers {
                let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
                    ConnectorError::Permanent(format!("invalid header name '{name}': {err}"))
                })?;
                let header_val = HeaderValue::from_str(value).map_err(|err| {
                    ConnectorError::Permanent(format!("invalid header value '{value}': {err}"))
                })?;
                headers.insert(header_name, header_val);
            }

            let mut request = self.http.request(method.clone(), &url).headers(headers);
            if let Some(payload) = &body {
                request = request.body(payload.clone());
            }

            let response = request.send().await.map_err(|err| {
                ConnectorError::Transient(format!("Microsoft Graph request failed: {err}"))
            })?;
            let status = response.status();
            let retry_after_ms = parse_retry_after_ms(response.headers());
            let bytes = response
                .bytes()
                .await
                .map_err(|err| {
                    ConnectorError::Transient(format!(
                        "Microsoft Graph response read failed: {err}"
                    ))
                })?
                .to_vec();

            if status == StatusCode::UNAUTHORIZED && !refreshed_auth {
                refreshed_auth = true;
                token = self.token_source.invalidate_and_refresh().await?;
                continue;
            }

            if matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
            ) {
                let wait_ms = retry_after_ms.unwrap_or(DEFAULT_RATE_LIMIT_RETRY_MS);
                if !retried_backoff && Duration::from_millis(wait_ms) <= self.max_inline_retry_wait
                {
                    retried_backoff = true;
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    continue;
                }
                return Err(ConnectorError::RateLimited {
                    retry_after_ms: wait_ms,
                });
            }

            if !status.is_success() && status != StatusCode::NOT_FOUND {
                return Err(classify_graph_error(status, &bytes, retry_after_ms));
            }

            return Ok((status, bytes));
        }
    }
}

pub(crate) fn percent_encode_segment(input: &str) -> String {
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

fn parse_retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(seconds.saturating_mul(1_000));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(raw) {
        let delta = dt.with_timezone(&chrono::Utc) - chrono::Utc::now();
        return Some(delta.num_milliseconds().max(0) as u64);
    }
    None
}

fn graph_error_code(body: &[u8]) -> Option<String> {
    serde_json::from_slice::<GraphErrorEnvelope>(body)
        .ok()
        .and_then(|env| env.error)
        .and_then(|err| err.code)
}

fn classify_graph_error(
    status: StatusCode,
    body: &[u8],
    retry_after_ms: Option<u64>,
) -> ConnectorError {
    let parsed = serde_json::from_slice::<GraphErrorEnvelope>(body)
        .ok()
        .and_then(|env| env.error);
    let code = parsed
        .as_ref()
        .and_then(|err| err.code.as_deref())
        .unwrap_or_default();
    let message = parsed
        .as_ref()
        .and_then(|err| err.message.as_deref())
        .unwrap_or_default();

    let summary = match (code.is_empty(), message.is_empty()) {
        (false, false) => format!("Microsoft Graph HTTP {status} ({code}: {message})"),
        (false, true) => format!("Microsoft Graph HTTP {status} ({code})"),
        (true, false) => format!("Microsoft Graph HTTP {status} ({message})"),
        (true, true) => format!("Microsoft Graph HTTP {status}"),
    };

    if status == StatusCode::GONE
        || code.eq_ignore_ascii_case("syncStateNotFound")
        || code.eq_ignore_ascii_case("resyncRequired")
        || code.eq_ignore_ascii_case("ErrorInvalidSyncStateData")
    {
        return ConnectorError::CursorExpired(summary);
    }
    if status == StatusCode::UNAUTHORIZED {
        return ConnectorError::AuthRevoked(summary);
    }
    if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE {
        return ConnectorError::RateLimited {
            retry_after_ms: retry_after_ms.unwrap_or(DEFAULT_RATE_LIMIT_RETRY_MS),
        };
    }
    if status.is_server_error() || status == StatusCode::REQUEST_TIMEOUT {
        return ConnectorError::Transient(summary);
    }
    if status == StatusCode::PRECONDITION_FAILED {
        return ConnectorError::Conflict412(summary);
    }
    if status == StatusCode::FORBIDDEN {
        return ConnectorError::Refused(summary);
    }
    ConnectorError::Permanent(summary)
}

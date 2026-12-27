use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::header::{
    AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER,
};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::Mutex;
use url::Url;
use zeroize::Zeroizing;

use crate::driver::ConnectorError;
use crate::google_cal_oauth::BearerTokenProvider;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(90);
const DEFAULT_MAX_RETRIES: usize = 3;
const DEFAULT_RETRY_BASE_DELAY: Duration = Duration::from_millis(250);
const MAX_RETRY_SLEEP: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct GoogleHttpConfig {
    pub timeout: Duration,
    pub max_retries: usize,
    pub retry_base_delay: Duration,
}

impl Default for GoogleHttpConfig {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_READ_TIMEOUT,
            max_retries: DEFAULT_MAX_RETRIES,
            retry_base_delay: DEFAULT_RETRY_BASE_DELAY,
        }
    }
}

#[derive(Debug)]
pub struct GoogleApiResponse {
    pub status: StatusCode,
    pub body: Vec<u8>,
}

impl GoogleApiResponse {
    pub fn json<T: DeserializeOwned>(&self) -> Result<T, ConnectorError> {
        serde_json::from_slice(&self.body).map_err(|err| {
            ConnectorError::Permanent(format!("invalid Google API JSON response: {err}"))
        })
    }
}

#[derive(Debug)]
pub enum GoogleApiError {
    Http {
        status: u16,
        reason: Option<String>,
        message: String,
    },
    Connector(ConnectorError),
}

impl GoogleApiError {
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Http { status, .. } => Some(*status),
            Self::Connector(_) => None,
        }
    }

    pub fn is_not_found(&self) -> bool {
        self.status() == Some(404)
    }

    pub fn is_gone(&self) -> bool {
        self.status() == Some(410)
    }

    pub fn is_forbidden(&self) -> bool {
        self.status() == Some(403)
    }

    pub fn is_conflict_412(&self) -> bool {
        self.status() == Some(412)
            || matches!(self, Self::Connector(ConnectorError::Conflict412(_)))
    }

    pub fn into_connector_error(self) -> ConnectorError {
        match self {
            Self::Connector(err) => err,
            Self::Http {
                status,
                reason,
                message,
            } => {
                let detail = match reason {
                    Some(reason) if !reason.is_empty() => {
                        format!("Google API HTTP {status} ({reason}): {message}")
                    }
                    _ => format!("Google API HTTP {status}: {message}"),
                };
                match status {
                    401 => ConnectorError::AuthRevoked(detail),
                    403 => ConnectorError::Refused(detail),
                    404 | 410 => ConnectorError::Refused(detail),
                    412 => ConnectorError::Conflict412(detail),
                    429 => ConnectorError::RateLimited {
                        retry_after_ms: 5_000,
                    },
                    500..=599 => ConnectorError::Transient(detail),
                    _ => ConnectorError::Permanent(detail),
                }
            }
        }
    }
}

impl From<ConnectorError> for GoogleApiError {
    fn from(value: ConnectorError) -> Self {
        Self::Connector(value)
    }
}

#[derive(Clone)]
pub struct GoogleHttpClient {
    http: reqwest::Client,
    token_source: Arc<dyn BearerTokenProvider>,
    active_token: Arc<Mutex<Option<Zeroizing<String>>>>,
    config: GoogleHttpConfig,
}

impl GoogleHttpClient {
    pub fn new(
        token_source: Arc<dyn BearerTokenProvider>,
        config: GoogleHttpConfig,
    ) -> Result<Self, ConnectorError> {
        let connect_timeout = config.timeout.min(DEFAULT_CONNECT_TIMEOUT);
        let http = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .read_timeout(config.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| {
                ConnectorError::Permanent(format!("failed to build Google API HTTP client: {err}"))
            })?;
        Ok(Self {
            http,
            token_source,
            active_token: Arc::new(Mutex::new(None)),
            config,
        })
    }

    pub async fn get(
        &self,
        url: &str,
        query: &[(&str, String)],
    ) -> Result<GoogleApiResponse, GoogleApiError> {
        self.request(Method::GET, url, query, None, &[]).await
    }

    pub async fn post_json(
        &self,
        url: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
        extra_headers: &[(HeaderName, String)],
    ) -> Result<GoogleApiResponse, GoogleApiError> {
        self.request(Method::POST, url, query, body, extra_headers)
            .await
    }

    pub async fn put_json(
        &self,
        url: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
        extra_headers: &[(HeaderName, String)],
    ) -> Result<GoogleApiResponse, GoogleApiError> {
        self.request(Method::PUT, url, query, body, extra_headers)
            .await
    }

    pub async fn patch_json(
        &self,
        url: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
        extra_headers: &[(HeaderName, String)],
    ) -> Result<GoogleApiResponse, GoogleApiError> {
        self.request(Method::PATCH, url, query, body, extra_headers)
            .await
    }

    pub async fn delete(
        &self,
        url: &str,
        query: &[(&str, String)],
        extra_headers: &[(HeaderName, String)],
    ) -> Result<GoogleApiResponse, GoogleApiError> {
        self.request(Method::DELETE, url, query, None, extra_headers)
            .await
    }

    pub async fn request(
        &self,
        method: Method,
        url: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
        extra_headers: &[(HeaderName, String)],
    ) -> Result<GoogleApiResponse, GoogleApiError> {
        let mut refreshed_after_401 = false;
        let mut attempt = 0usize;

        let request_url = if query.is_empty() {
            url.to_string()
        } else {
            let mut parsed = Url::parse(url).map_err(|err| {
                ConnectorError::Permanent(format!("invalid Google API URL '{url}': {err}"))
            })?;
            {
                let mut pairs = parsed.query_pairs_mut();
                for (k, v) in query {
                    pairs.append_pair(k, v);
                }
            }
            parsed.to_string()
        };

        let is_idempotent = matches!(
            method,
            Method::GET | Method::HEAD | Method::PUT | Method::DELETE
        );

        loop {
            let token = self.current_token().await?;
            let mut req = self.http.request(method.clone(), &request_url);
            let auth_value = HeaderValue::from_str(&format!("Bearer {}", token.as_str()))
                .map_err(|_| ConnectorError::AuthRevoked("invalid bearer token".to_string()))?;
            req = req.header(AUTHORIZATION, auth_value);
            for (name, val) in extra_headers {
                if let Ok(header_val) = HeaderValue::from_str(val) {
                    req = req.header(name, header_val);
                }
            }
            if let Some(payload) = body {
                let encoded = serde_json::to_vec(payload).map_err(|err| {
                    ConnectorError::Permanent(format!("failed serializing JSON body: {err}"))
                })?;
                req = req
                    .header(CONTENT_TYPE, "application/json; charset=utf-8")
                    .body(encoded);
            }

            let response = match req.send().await {
                Ok(resp) => resp,
                Err(err) => {
                    if is_idempotent && attempt < self.config.max_retries {
                        attempt += 1;
                        tokio::time::sleep(self.backoff_delay(attempt, None)).await;
                        continue;
                    }
                    return Err(GoogleApiError::Connector(ConnectorError::Transient(
                        format!("Google API request failed: {err}"),
                    )));
                }
            };

            let status = response.status();
            let headers = response.headers().clone();
            let bytes = match response.bytes().await {
                Ok(b) => b.to_vec(),
                Err(err) => {
                    if is_idempotent && attempt < self.config.max_retries {
                        attempt += 1;
                        tokio::time::sleep(self.backoff_delay(attempt, None)).await;
                        continue;
                    }
                    return Err(GoogleApiError::Connector(ConnectorError::Transient(
                        format!("Google API response read failed: {err}"),
                    )));
                }
            };

            if status.is_success() {
                return Ok(GoogleApiResponse {
                    status,
                    body: bytes,
                });
            }

            if status == StatusCode::UNAUTHORIZED {
                if !refreshed_after_401 {
                    refreshed_after_401 = true;
                    self.refresh_once_after_401(&token).await?;
                    continue;
                }
                let (_, message) = parse_google_error(&bytes, status);
                return Err(GoogleApiError::Connector(ConnectorError::AuthRevoked(
                    format!("Google API returned HTTP 401: {message}"),
                )));
            }

            let (reason, message) = parse_google_error(&bytes, status);
            let is_rate_limited = status == StatusCode::TOO_MANY_REQUESTS
                || (status == StatusCode::FORBIDDEN
                    && matches!(
                        reason.as_deref(),
                        Some("rateLimitExceeded" | "userRateLimitExceeded")
                    ));

            if is_rate_limited || status.is_server_error() {
                let retry_after = parse_retry_after(&headers);
                let can_retry = is_rate_limited || is_idempotent;
                if can_retry && attempt < self.config.max_retries {
                    attempt += 1;
                    tokio::time::sleep(self.backoff_delay(attempt, retry_after)).await;
                    continue;
                }
                if is_rate_limited {
                    let retry_after_ms = retry_after
                        .unwrap_or_else(|| self.backoff_delay(attempt + 1, None))
                        .as_millis() as u64;
                    return Err(GoogleApiError::Connector(ConnectorError::RateLimited {
                        retry_after_ms: retry_after_ms.max(1),
                    }));
                }
                return Err(GoogleApiError::Connector(ConnectorError::Transient(
                    format!("Google API returned HTTP {}: {message}", status.as_u16()),
                )));
            }

            return Err(GoogleApiError::Http {
                status: status.as_u16(),
                reason,
                message,
            });
        }
    }

    async fn current_token(&self) -> Result<Zeroizing<String>, ConnectorError> {
        let token = self.token_source.bearer_token().await?;
        let mut guard = self.active_token.lock().await;
        *guard = Some(token.clone());
        Ok(token)
    }

    async fn refresh_once_after_401(
        &self,
        rejected_token: &Zeroizing<String>,
    ) -> Result<Zeroizing<String>, ConnectorError> {
        let mut guard = self.active_token.lock().await;
        // Coalesce concurrent 401s so only one refresh request hits Google's token endpoint.
        if let Some(current) = guard.as_ref()
            && current.as_str() != rejected_token.as_str()
        {
            return Ok(current.clone());
        }
        let refreshed = self.token_source.invalidate_and_refresh().await?;
        *guard = Some(refreshed.clone());
        Ok(refreshed)
    }

    fn backoff_delay(&self, attempt: usize, retry_after: Option<Duration>) -> Duration {
        let shift = attempt.saturating_sub(1).min(8) as u32;
        let base_ms = self.config.retry_base_delay.as_millis() as u64;
        let exp = Duration::from_millis(base_ms.saturating_mul(1u64 << shift));
        retry_after.unwrap_or(exp).max(exp).min(MAX_RETRY_SLEEP)
    }
}

#[derive(Deserialize)]
struct GoogleErrorEnvelope {
    error: Option<GoogleErrorBody>,
}

#[derive(Deserialize)]
struct GoogleErrorBody {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    errors: Vec<GoogleErrorEntry>,
}

#[derive(Deserialize)]
struct GoogleErrorEntry {
    #[serde(default)]
    reason: Option<String>,
}

fn parse_google_error(body: &[u8], status: StatusCode) -> (Option<String>, String) {
    if let Ok(env) = serde_json::from_slice::<GoogleErrorEnvelope>(body)
        && let Some(err) = env.error
    {
        let reason = err.errors.into_iter().find_map(|entry| entry.reason);
        let message = err
            .message
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| status.to_string());
        return (reason, message);
    }
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        (None, status.to_string())
    } else {
        (None, trimmed.chars().take(200).collect())
    }
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs).min(MAX_RETRY_SLEEP));
    }
    let dt = DateTime::parse_from_rfc2822(raw).ok()?.with_timezone(&Utc);
    let delta = (dt - Utc::now()).to_std().ok()?;
    Some(delta.min(MAX_RETRY_SLEEP))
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

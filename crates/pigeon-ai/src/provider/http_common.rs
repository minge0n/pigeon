use std::time::Duration;

use reqwest::header::RETRY_AFTER;
use reqwest::{Client, Response};
use url::Url;

use crate::error::AiError;
use crate::settings::AiProviderKind;

pub const DEFAULT_HTTP_TIMEOUT_MS: u64 = 120_000;
const CONNECT_TIMEOUT_SECS: u64 = 15;

pub fn build_http_client(provider: AiProviderKind) -> Result<Client, AiError> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .user_agent(concat!("pigeon-ai/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| AiError::Transport {
            provider,
            detail: err.to_string(),
        })
}

pub fn openai_model_rejects_temperature(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.starts_with("gpt-5")
        || lower.starts_with("gpt-6")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
}

pub fn anthropic_model_rejects_temperature(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.starts_with("claude-")
        && (lower.contains("-5-")
            || lower.contains("-5.")
            || lower.ends_with("-5")
            || lower.contains("opus-4-7"))
}

pub fn normalize_base_url(base_url: &str, provider: AiProviderKind) -> Result<String, AiError> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let parsed = Url::parse(trimmed)
        .map_err(|err| AiError::InvalidRequest(format!("invalid {provider} base_url: {err}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AiError::InvalidRequest(format!(
            "{provider} base_url must use http or https"
        )));
    }
    Ok(trimmed.to_owned())
}

pub fn request_timeout(timeout_ms: Option<u64>) -> Duration {
    Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_HTTP_TIMEOUT_MS).max(1))
}

pub fn map_reqwest_error(provider: AiProviderKind, err: reqwest::Error) -> AiError {
    if err.is_timeout() {
        return AiError::Timeout { provider };
    }
    AiError::Transport {
        provider,
        detail: err.without_url().to_string(),
    }
}

pub async fn map_http_error(provider: AiProviderKind, response: Response) -> AiError {
    let status = response.status().as_u16();
    let retry_after_secs = response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());

    let raw_body = response.text().await.unwrap_or_default();
    let detail =
        extract_error_message(&raw_body).unwrap_or_else(|| truncate_detail(&raw_body, 256));

    match status {
        401 | 403 => AiError::AuthRequired { provider, detail },
        429 => AiError::RateLimited {
            provider,
            retry_after_secs,
            detail,
        },
        _ => AiError::ProviderHttp {
            provider,
            status,
            detail,
        },
    }
}

fn extract_error_message(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    value
        .get("error")
        .and_then(|e| e.get("message").or(Some(e)))
        .and_then(|v| v.as_str())
        .or_else(|| value.get("message").and_then(|v| v.as_str()))
        .map(|s| truncate_detail(s, 256))
}

fn truncate_detail(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let truncated: String = trimmed.chars().take(max_chars).collect();
    format!("{truncated}...")
}

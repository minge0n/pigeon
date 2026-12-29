use thiserror::Error;

use crate::settings::AiProviderKind;

#[derive(Debug, Error)]
pub enum AiError {
    #[error("AI features are disabled")]
    Disabled,

    #[error("{provider} authentication required: {detail}")]
    AuthRequired {
        provider: AiProviderKind,
        detail: String,
    },

    #[error("{provider} rate limit exceeded: {detail}")]
    RateLimited {
        provider: AiProviderKind,
        retry_after_secs: Option<u64>,
        detail: String,
    },

    #[error("{provider} request timed out")]
    Timeout { provider: AiProviderKind },

    #[error("invalid AI request: {0}")]
    InvalidRequest(String),

    #[error("{provider} returned HTTP {status}: {detail}")]
    ProviderHttp {
        provider: AiProviderKind,
        status: u16,
        detail: String,
    },

    #[error("{provider} transport error: {detail}")]
    Transport {
        provider: AiProviderKind,
        detail: String,
    },

    #[error("AI CLI binary not found: {binary}")]
    CliNotFound { binary: String },

    #[error("AI subprocess failed: {detail}")]
    Subprocess { detail: String },

    #[error("structured AI output was invalid: {detail}")]
    StructuredOutputInvalid { detail: String, raw_output: String },

    #[error("AI request was cancelled")]
    Cancelled,
}

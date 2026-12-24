use thiserror::Error;

#[derive(Debug, Error)]
pub enum PimCoreError {
    #[error("invalid {kind} identifier: {value}")]
    InvalidId { kind: &'static str, value: String },

    #[error("invalid {kind} value: {value}")]
    InvalidEnumValue { kind: &'static str, value: String },

    #[error("failed to parse MIME message: {0}")]
    MimeParseFailed(String),

    #[error("failed to build MIME message: {0}")]
    MimeBuildFailed(String),

    #[error("failed to rewrite HTML content: {0}")]
    HtmlRewriteFailed(String),
}

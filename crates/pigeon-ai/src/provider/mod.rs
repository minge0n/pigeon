pub mod anthropic;
pub mod claude_cli;
pub mod gemini;
mod http_common;
pub mod openai;
mod sse;

use async_trait::async_trait;

use crate::error::AiError;
use crate::settings::AiProviderKind;
use crate::types::{AiRequest, AiResponse, AiStream, ProviderAvailability};

#[async_trait]
pub trait AiProvider: Send + Sync {
    fn kind(&self) -> AiProviderKind;

    async fn complete(&self, request: &AiRequest) -> Result<AiResponse, AiError>;

    async fn stream(&self, request: &AiRequest) -> Result<AiStream, AiError>;

    async fn probe(&self) -> Result<ProviderAvailability, AiError>;
}

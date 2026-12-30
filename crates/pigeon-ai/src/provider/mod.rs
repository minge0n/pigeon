pub mod agy_cli;
pub mod anthropic;
pub mod chatgpt_oauth;
pub mod claude_cli;
pub(crate) mod cli_common;
pub mod gemini;
mod http_common;
pub mod openai;
mod sse;

use async_trait::async_trait;

use crate::error::AiError;
use crate::settings::AiProviderKind;
use crate::types::{
    AiModelInfo, AiRequest, AiResponse, AiStream, ProviderAvailability, ProviderToolTurnRequest,
    ProviderToolTurnResponse,
};

#[async_trait]
pub trait AiProvider: Send + Sync {
    fn kind(&self) -> AiProviderKind;

    fn supports_images(&self) -> bool {
        self.kind().supports_images()
    }

    async fn complete(&self, request: &AiRequest) -> Result<AiResponse, AiError>;

    async fn stream(&self, request: &AiRequest) -> Result<AiStream, AiError>;

    async fn probe(&self) -> Result<ProviderAvailability, AiError>;

    async fn list_models(&self) -> Result<Vec<AiModelInfo>, AiError> {
        Ok(Vec::new())
    }

    async fn complete_tool_turn(
        &self,
        request: &ProviderToolTurnRequest,
    ) -> Result<ProviderToolTurnResponse, AiError> {
        let _ = request;
        Err(AiError::InvalidRequest(format!(
            "{} does not implement tool turns",
            self.kind()
        )))
    }
}

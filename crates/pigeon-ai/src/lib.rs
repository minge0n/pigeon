#![forbid(unsafe_code)]

mod error;
mod json_extract;
mod provider;
mod runtime;
mod secret;
mod settings;
pub mod tasks;
mod types;

pub use error::AiError;
pub use json_extract::parse_structured_json;
pub use provider::AiProvider;
pub use provider::anthropic::AnthropicProvider;
pub use provider::claude_cli::ClaudeAgentCliProvider;
pub use provider::gemini::GeminiProvider;
pub use provider::openai::OpenAiCompatibleProvider;
pub use runtime::{
    AiRuntime, CredentialStore, DefaultProviderFactory, NoCredentials, ProviderFactory,
    StaticCredentialStore,
};
pub use secret::SecretString;
pub use settings::{
    AiCapability, AiProviderConfig, AiProviderKind, AiSettings, DEFAULT_ANTHROPIC_BASE_URL,
    DEFAULT_ANTHROPIC_MODEL, DEFAULT_CLAUDE_CLI_TIMEOUT_SECS, DEFAULT_GEMINI_BASE_URL,
    DEFAULT_GEMINI_MODEL, DEFAULT_LM_STUDIO_BASE_URL, DEFAULT_OLLAMA_BASE_URL,
    DEFAULT_OPENAI_BASE_URL, DEFAULT_OPENAI_MODEL,
};
pub use types::{
    AiMessage, AiRequest, AiResponse, AiRole, AiStream, AiStreamEvent, JsonSchemaSpec,
    ProviderAvailability, StructuredAiResponse, TokenUsage,
};

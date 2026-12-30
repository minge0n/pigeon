#![forbid(unsafe_code)]

mod chat;
mod error;
mod image_prepare;
mod json_extract;
mod prompt_safety;
mod provider;
mod runtime;
mod secret;
mod settings;
pub mod tasks;
mod tools;
mod types;

pub use chat::{
    AiChatSession, ChatTurnConfig, ChatTurnEvent, ChatTurnOutcome, DEFAULT_MAX_TOOL_ROUNDS,
    DEFAULT_SIDEBAR_CHAT_SYSTEM_PROMPT, MAX_CHAT_HISTORY_CHARS, MAX_CHAT_HISTORY_IMAGE_BYTES,
    MAX_PENDING_ACTIONS_PER_TURN, MAX_TOOL_CALLS_PER_STEP, PersistedChatSession,
};
pub use error::AiError;
pub use image_prepare::MAX_PROVIDER_IMAGE_BASE64_BYTES;
pub use json_extract::parse_structured_json;
pub use prompt_safety::{UNTRUSTED_MAIL_DATA_INSTRUCTION, wrap_untrusted_mail_data};
pub use provider::AiProvider;
pub use provider::agy_cli::{
    AGY_APP_DATA_DIR_NAME, AGY_DENY_ALL_SETTINGS, AgyCliProvider, prune_agy_ephemeral_artifacts,
};
pub use provider::anthropic::AnthropicProvider;
pub use provider::chatgpt_oauth::{
    ChatGptOAuthCredentials, ChatGptOAuthProvider, SIWC_CLIENT_ID_ENV, SIWC_DEFAULT_AGENT_NAME,
    SIWC_DYNAMIC_CLIENT_ID, SIWC_RESOURCE, SIWC_SCOPE, SiwcAuthConfig, SiwcAuthFlow,
    resolve_siwc_client_id_from_lookup, resolve_siwc_client_id_override,
};
pub use provider::claude_cli::ClaudeAgentCliProvider;
pub use provider::cli_common::MAX_CLI_OUTPUT_BYTES;
pub use provider::gemini::GeminiProvider;
pub use provider::openai::OpenAiCompatibleProvider;
pub use runtime::{
    AiRuntime, CredentialStore, DefaultProviderFactory, NoCredentials, ProviderFactory,
    StaticCredentialStore,
};
pub use secret::SecretString;
pub use settings::{
    AgyEffort, AiCapability, AiOutputLanguage, AiProviderConfig, AiProviderKind, AiSettings,
    DEFAULT_AGY_MODEL, DEFAULT_ANTHROPIC_BASE_URL, DEFAULT_ANTHROPIC_MODEL,
    DEFAULT_CHATGPT_API_BASE_URL, DEFAULT_CHATGPT_AUTH_BASE_URL, DEFAULT_CHATGPT_MODEL,
    DEFAULT_CLAUDE_CLI_TIMEOUT_SECS, DEFAULT_GEMINI_BASE_URL, DEFAULT_GEMINI_MODEL,
    DEFAULT_LM_STUDIO_BASE_URL, DEFAULT_OLLAMA_BASE_URL, DEFAULT_OPENAI_BASE_URL,
    DEFAULT_OPENAI_MODEL, split_agy_model_effort_suffix,
};
pub use tools::{
    PendingChatAction, PigeonReadToolCall, PigeonToolCall, PigeonToolCatalog, PigeonToolExecutor,
    PigeonToolId, PigeonToolOutput, READ_ATTACHMENT_TOOL_NAME, TriageAction,
    parse_pigeon_tool_call,
};
pub use types::{
    AiMessage, AiModelInfo, AiRequest, AiResponse, AiRole, AiStream, AiStreamEvent,
    ChatImageAttachment, ChatTranscriptMessage, JsonSchemaSpec, MAX_CHAT_IMAGE_BYTES,
    MAX_CHAT_IMAGES_PER_TURN, ProviderAvailability, ProviderToolTurnRequest,
    ProviderToolTurnResponse, StructuredAiResponse, TokenUsage, ToolCallRequest, ToolDefinition,
    ToolResultMessage, ToolSafety, validate_chat_images,
};

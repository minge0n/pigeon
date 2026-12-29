use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-4-5";
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-4.1-mini";
pub const DEFAULT_OLLAMA_BASE_URL: &str = "http://127.0.0.1:11434/v1";
pub const DEFAULT_LM_STUDIO_BASE_URL: &str = "http://127.0.0.1:1234/v1";
pub const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
pub const DEFAULT_GEMINI_MODEL: &str = "gemini-2.5-flash";
pub const DEFAULT_CHATGPT_AUTH_BASE_URL: &str = "https://auth.openai.com";
pub const DEFAULT_CHATGPT_API_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_CHATGPT_MODEL: &str = "gpt-5";
pub const DEFAULT_CLAUDE_CLI_TIMEOUT_SECS: u64 = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiCapability {
    EventExtraction,
    ThreadSummary,
    NaturalLanguageSearch,
    ComposeAssist,
    TriageAndGuardrails,
    SidebarChat,
}

impl AiCapability {
    pub const ALL: [Self; 6] = [
        Self::EventExtraction,
        Self::ThreadSummary,
        Self::NaturalLanguageSearch,
        Self::ComposeAssist,
        Self::TriageAndGuardrails,
        Self::SidebarChat,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgyEffort {
    Low,
    Medium,
    High,
    Xhigh,
}

impl AgyEffort {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiProviderKind {
    Anthropic,
    OpenAiCompatible,
    Gemini,
    ChatGptOAuth,
    ClaudeAgentCli,
    AgyCli,
}

impl fmt::Display for AiProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Anthropic => f.write_str("anthropic"),
            Self::OpenAiCompatible => f.write_str("openai_compatible"),
            Self::Gemini => f.write_str("gemini"),
            Self::ChatGptOAuth => f.write_str("chatgpt_oauth"),
            Self::ClaudeAgentCli => f.write_str("claude_agent_cli"),
            Self::AgyCli => f.write_str("agy_cli"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AiProviderConfig {
    Anthropic {
        #[serde(default = "default_anthropic_base_url")]
        base_url: String,
        #[serde(default = "default_anthropic_model")]
        model: String,
        #[serde(default = "default_anthropic_credential_key")]
        credential_key: String,
    },
    OpenAiCompatible {
        #[serde(default = "default_openai_base_url")]
        base_url: String,
        #[serde(default = "default_openai_model")]
        model: String,
        #[serde(default)]
        credential_key: Option<String>,
        #[serde(default = "default_true")]
        requires_api_key: bool,
    },
    Gemini {
        #[serde(default = "default_gemini_base_url")]
        base_url: String,
        #[serde(default = "default_gemini_model")]
        model: String,
        #[serde(default = "default_gemini_credential_key")]
        credential_key: String,
    },
    ChatGptOAuth {
        #[serde(default = "default_chatgpt_auth_base_url")]
        auth_base_url: String,
        #[serde(default = "default_chatgpt_api_base_url")]
        api_base_url: String,
        #[serde(default = "default_chatgpt_model")]
        model: String,
        #[serde(default = "default_chatgpt_credential_key")]
        credential_key: String,
    },
    ClaudeAgentCli {
        #[serde(default)]
        binary_path: Option<PathBuf>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default = "default_cli_timeout_secs")]
        timeout_secs: u64,
    },
    AgyCli {
        #[serde(default)]
        binary_path: Option<PathBuf>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        effort: Option<AgyEffort>,
        #[serde(default = "default_cli_timeout_secs")]
        timeout_secs: u64,
    },
}

impl Default for AiProviderConfig {
    fn default() -> Self {
        Self::anthropic(DEFAULT_ANTHROPIC_MODEL)
    }
}

impl AiProviderConfig {
    pub fn anthropic(model: impl Into<String>) -> Self {
        Self::Anthropic {
            base_url: default_anthropic_base_url(),
            model: model.into(),
            credential_key: default_anthropic_credential_key(),
        }
    }

    pub fn openai(model: impl Into<String>) -> Self {
        Self::OpenAiCompatible {
            base_url: default_openai_base_url(),
            model: model.into(),
            credential_key: Some("openai".to_owned()),
            requires_api_key: true,
        }
    }

    pub fn ollama(model: impl Into<String>) -> Self {
        Self::OpenAiCompatible {
            base_url: DEFAULT_OLLAMA_BASE_URL.to_owned(),
            model: model.into(),
            credential_key: None,
            requires_api_key: false,
        }
    }

    pub fn lm_studio(model: impl Into<String>) -> Self {
        Self::OpenAiCompatible {
            base_url: DEFAULT_LM_STUDIO_BASE_URL.to_owned(),
            model: model.into(),
            credential_key: None,
            requires_api_key: false,
        }
    }

    pub fn gemini(model: impl Into<String>) -> Self {
        Self::Gemini {
            base_url: default_gemini_base_url(),
            model: model.into(),
            credential_key: default_gemini_credential_key(),
        }
    }

    pub fn chatgpt_oauth(model: impl Into<String>) -> Self {
        Self::ChatGptOAuth {
            auth_base_url: default_chatgpt_auth_base_url(),
            api_base_url: default_chatgpt_api_base_url(),
            model: model.into(),
            credential_key: default_chatgpt_credential_key(),
        }
    }

    pub fn claude_agent_cli() -> Self {
        Self::ClaudeAgentCli {
            binary_path: None,
            model: None,
            timeout_secs: DEFAULT_CLAUDE_CLI_TIMEOUT_SECS,
        }
    }

    pub fn agy_cli() -> Self {
        Self::AgyCli {
            binary_path: None,
            model: None,
            effort: None,
            timeout_secs: DEFAULT_CLAUDE_CLI_TIMEOUT_SECS,
        }
    }

    pub fn kind(&self) -> AiProviderKind {
        match self {
            Self::Anthropic { .. } => AiProviderKind::Anthropic,
            Self::OpenAiCompatible { .. } => AiProviderKind::OpenAiCompatible,
            Self::Gemini { .. } => AiProviderKind::Gemini,
            Self::ChatGptOAuth { .. } => AiProviderKind::ChatGptOAuth,
            Self::ClaudeAgentCli { .. } => AiProviderKind::ClaudeAgentCli,
            Self::AgyCli { .. } => AiProviderKind::AgyCli,
        }
    }

    pub fn credential_key(&self) -> Option<&str> {
        match self {
            Self::Anthropic { credential_key, .. }
            | Self::Gemini { credential_key, .. }
            | Self::ChatGptOAuth { credential_key, .. } => Some(credential_key.as_str()),
            Self::OpenAiCompatible { credential_key, .. } => credential_key.as_deref(),
            Self::ClaudeAgentCli { .. } | Self::AgyCli { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiSettings {
    pub enabled: bool,
    pub event_extraction: bool,
    pub thread_summary: bool,
    pub nl_search: bool,
    pub compose_assist: bool,
    pub triage_and_guardrails: bool,
    pub sidebar_chat: bool,
    pub provider: AiProviderConfig,
}

impl Default for AiSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            event_extraction: true,
            thread_summary: true,
            nl_search: true,
            compose_assist: true,
            triage_and_guardrails: true,
            sidebar_chat: true,
            provider: AiProviderConfig::default(),
        }
    }
}

impl AiSettings {
    pub fn is_capability_enabled(&self, capability: AiCapability) -> bool {
        if !self.enabled {
            return false;
        }
        match capability {
            AiCapability::EventExtraction => self.event_extraction,
            AiCapability::ThreadSummary => self.thread_summary,
            AiCapability::NaturalLanguageSearch => self.nl_search,
            AiCapability::ComposeAssist => self.compose_assist,
            AiCapability::TriageAndGuardrails => self.triage_and_guardrails,
            AiCapability::SidebarChat => self.sidebar_chat,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_anthropic_base_url() -> String {
    DEFAULT_ANTHROPIC_BASE_URL.to_owned()
}

fn default_anthropic_model() -> String {
    DEFAULT_ANTHROPIC_MODEL.to_owned()
}

fn default_anthropic_credential_key() -> String {
    "anthropic".to_owned()
}

fn default_openai_base_url() -> String {
    DEFAULT_OPENAI_BASE_URL.to_owned()
}

fn default_openai_model() -> String {
    DEFAULT_OPENAI_MODEL.to_owned()
}

fn default_gemini_base_url() -> String {
    DEFAULT_GEMINI_BASE_URL.to_owned()
}

fn default_gemini_model() -> String {
    DEFAULT_GEMINI_MODEL.to_owned()
}

fn default_gemini_credential_key() -> String {
    "gemini".to_owned()
}

fn default_chatgpt_auth_base_url() -> String {
    DEFAULT_CHATGPT_AUTH_BASE_URL.to_owned()
}

fn default_chatgpt_api_base_url() -> String {
    DEFAULT_CHATGPT_API_BASE_URL.to_owned()
}

fn default_chatgpt_model() -> String {
    DEFAULT_CHATGPT_MODEL.to_owned()
}

fn default_chatgpt_credential_key() -> String {
    "chatgpt_oauth".to_owned()
}

fn default_cli_timeout_secs() -> u64 {
    DEFAULT_CLAUDE_CLI_TIMEOUT_SECS
}

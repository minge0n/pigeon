use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-5-6";
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-5.2";
pub const DEFAULT_OLLAMA_BASE_URL: &str = "http://127.0.0.1:11434/v1";
pub const DEFAULT_LM_STUDIO_BASE_URL: &str = "http://127.0.0.1:1234/v1";
pub const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
pub const DEFAULT_GEMINI_MODEL: &str = "gemini-3-flash-preview";
pub const DEFAULT_CHATGPT_AUTH_BASE_URL: &str = "https://auth.openai.com";
pub const DEFAULT_CHATGPT_API_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_CHATGPT_MODEL: &str = "gpt-5.2";
pub const DEFAULT_AGY_MODEL: &str = "gemini-4-neon";
pub const DEFAULT_CLAUDE_CLI_TIMEOUT_SECS: u64 = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiCapability {
    EventExtraction,
    ThreadSummary,
    NaturalLanguageSearch,
    ComposeAssist,
    SidebarChat,
}

impl AiCapability {
    pub const ALL: [Self; 5] = [
        Self::EventExtraction,
        Self::ThreadSummary,
        Self::NaturalLanguageSearch,
        Self::ComposeAssist,
        Self::SidebarChat,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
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

    pub fn from_suffix(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            _ => None,
        }
    }
}

pub fn known_agy_supported_efforts(base_model: &str) -> Option<&'static [AgyEffort]> {
    const ALL_EFFORTS: &[AgyEffort] = &[
        AgyEffort::Low,
        AgyEffort::Medium,
        AgyEffort::High,
        AgyEffort::Xhigh,
    ];
    const UP_TO_HIGH: &[AgyEffort] = &[AgyEffort::Low, AgyEffort::Medium, AgyEffort::High];
    const NO_EFFORT: &[AgyEffort] = &[];

    match base_model {
        "gemini-4-neon" | "gemini-helium" | "gemini-4-hydrogen" => Some(ALL_EFFORTS),
        "gemini-4-carbon" | "claude-opus-5-5" | "claude-sonnet-5-5" => Some(UP_TO_HIGH),
        "gemini-pro-orchestrator" | "gemini-pro-orchestrator-neon" => Some(NO_EFFORT),
        _ => None,
    }
}

pub fn split_agy_model_effort_suffix(model: &str) -> (&str, Option<AgyEffort>) {
    let trimmed = model.trim();
    let Some((base, suffix)) = trimmed.rsplit_once('-') else {
        return (trimmed, None);
    };
    if base.is_empty() {
        return (trimmed, None);
    }
    match AgyEffort::from_suffix(suffix) {
        Some(effort) => (base, Some(effort)),
        None => (trimmed, None),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiOutputLanguage {
    #[default]
    Auto,
    #[serde(alias = "ko")]
    Korean,
    #[serde(alias = "en")]
    English,
    #[serde(alias = "ja")]
    Japanese,
    #[serde(alias = "zh-Hans", alias = "zh_hans", alias = "zh-CN")]
    ChineseSimplified,
    #[serde(alias = "zh-Hant", alias = "zh_hant", alias = "zh-TW")]
    ChineseTraditional,
    #[serde(alias = "es")]
    Spanish,
    #[serde(alias = "fr")]
    French,
    #[serde(alias = "de")]
    German,
}

impl AiOutputLanguage {
    pub const ALL: [Self; 9] = [
        Self::Auto,
        Self::Korean,
        Self::English,
        Self::Japanese,
        Self::ChineseSimplified,
        Self::ChineseTraditional,
        Self::Spanish,
        Self::French,
        Self::German,
    ];

    pub const fn code(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Korean => "ko",
            Self::English => "en",
            Self::Japanese => "ja",
            Self::ChineseSimplified => "zh-Hans",
            Self::ChineseTraditional => "zh-Hant",
            Self::Spanish => "es",
            Self::French => "fr",
            Self::German => "de",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Match email or prompt",
            Self::Korean => "Korean",
            Self::English => "English",
            Self::Japanese => "Japanese",
            Self::ChineseSimplified => "Chinese (Simplified)",
            Self::ChineseTraditional => "Chinese (Traditional)",
            Self::Spanish => "Spanish",
            Self::French => "French",
            Self::German => "German",
        }
    }

    const fn prompt_name(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Korean => Some("Korean"),
            Self::English => Some("English"),
            Self::Japanese => Some("Japanese"),
            Self::ChineseSimplified => Some("Simplified Chinese"),
            Self::ChineseTraditional => Some("Traditional Chinese"),
            Self::Spanish => Some("Spanish"),
            Self::French => Some("French"),
            Self::German => Some("German"),
        }
    }

    pub fn prompt_directive(self, capability: AiCapability) -> Option<String> {
        match (capability, self.prompt_name()) {
            (AiCapability::NaturalLanguageSearch, _) => None,
            (AiCapability::SidebarChat, None) => Some(
                "Reply in the same language as the user's message. Never translate JSON keys, tool names, tool argument keys, or enum values."
                    .to_owned(),
            ),
            (AiCapability::SidebarChat, Some(lang)) => Some(format!(
                "Write all assistant prose replies in {lang} unless the user explicitly asks for another language in their prompt. Never translate JSON keys, tool names, tool argument keys, or enum values."
            )),
            (AiCapability::ThreadSummary, None) => Some(
                "Write the summary, decisions, open_questions, and action_items in the primary language of the email thread. Keep all JSON keys and message_id citations exact and untranslated."
                    .to_owned(),
            ),
            (AiCapability::ThreadSummary, Some(lang)) => Some(format!(
                "Write the summary, decisions, open_questions, and action_items in {lang}. Keep all JSON keys and message_id citations exact and untranslated."
            )),
            (AiCapability::ComposeAssist, None) => Some(
                "Write in the language of the draft, email thread, or user instruction. Keep all JSON keys untranslated."
                    .to_owned(),
            ),
            (AiCapability::ComposeAssist, Some(lang)) => Some(format!(
                "Write the email reply in {lang} unless the user's instruction explicitly requests writing in another specific language. Keep all JSON keys untranslated."
            )),
            (AiCapability::EventExtraction, None) => Some(
                "Keep JSON keys, RFC 3339 timestamps, YYYY-MM-DD dates, IANA timezones, URLs, and email addresses strictly canonical and untranslated."
                    .to_owned(),
            ),
            (AiCapability::EventExtraction, Some(lang)) => Some(format!(
                "Write any descriptive extracted text in {lang} while preserving original proper-noun event titles, exact source_quote excerpts, JSON keys, RFC 3339 timestamps, YYYY-MM-DD dates, IANA timezones, URLs, and email addresses strictly canonical and untranslated."
            )),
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

impl AiProviderKind {
    pub const fn supports_images(self) -> bool {
        match self {
            Self::Anthropic
            | Self::OpenAiCompatible
            | Self::Gemini
            | Self::ChatGptOAuth
            | Self::ClaudeAgentCli
            | Self::AgyCli => true,
        }
    }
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

    pub fn normalize(&mut self) {
        match self {
            Self::AgyCli { model, effort, .. } => {
                if let Some(raw_model) = model.as_deref() {
                    let trimmed = raw_model.trim();
                    if trimmed.is_empty() {
                        *model = None;
                        return;
                    }
                    let (base, suffix_effort) = split_agy_model_effort_suffix(trimmed);
                    if let Some(parsed_effort) = suffix_effort
                        && known_agy_supported_efforts(base)
                            .is_some_and(|levels| !levels.is_empty())
                    {
                        *model = Some(base.to_owned());
                        if effort.is_none() {
                            *effort = Some(parsed_effort);
                        }
                    } else if trimmed.len() != raw_model.len() {
                        *model = Some(trimmed.to_owned());
                    }
                }
            }
            Self::ChatGptOAuth { model, .. } => {
                let trimmed = model.trim();
                if trimmed.is_empty() {
                    *model = default_chatgpt_model();
                } else if trimmed.len() != model.len() {
                    *model = trimmed.to_owned();
                }
            }
            _ => {}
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
    pub sidebar_chat: bool,
    pub output_language: AiOutputLanguage,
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
            sidebar_chat: true,
            output_language: AiOutputLanguage::default(),
            provider: AiProviderConfig::default(),
        }
    }
}

impl AiSettings {
    pub fn normalize(&mut self) {
        self.provider.normalize();
    }

    pub fn normalized(mut self) -> Self {
        self.normalize();
        self
    }

    pub fn is_capability_enabled(&self, capability: AiCapability) -> bool {
        if !self.enabled {
            return false;
        }
        match capability {
            AiCapability::EventExtraction => self.event_extraction,
            AiCapability::ThreadSummary => self.thread_summary,
            AiCapability::NaturalLanguageSearch => self.nl_search,
            AiCapability::ComposeAssist => self.compose_assist,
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

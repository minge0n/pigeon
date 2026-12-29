use gpui::{App, Global, SharedString};
use pigeon_ai::{AiCapability, AiError, AiProviderKind, AiSettings};

use crate::actions::{offer_ai_chat_in_menus, rebind_keys};
use crate::bridge::{BackendError, MailUiBackend};

const DETAIL_MAX_CHARS: usize = 160;

/// What the user lets AI do, for every window. A window that observes this drops what was turned
/// off, and with it the requests that still run.
#[derive(Default)]
pub struct AiFeatures(AiSettings);

impl Global for AiFeatures {}

pub(crate) fn settings(cx: &App) -> AiSettings {
    cx.try_global::<AiFeatures>()
        .map(|features| features.0.clone())
        .unwrap_or_default()
}

pub fn offers(capability: AiCapability, cx: &App) -> bool {
    cx.try_global::<AiFeatures>()
        .is_some_and(|features| features.0.is_capability_enabled(capability))
}

/// Reads what the user chose before.
pub(crate) fn prepare(backend: &dyn MailUiBackend, cx: &mut App) {
    adopt(backend.ai_settings(), cx);
}

/// Saves the choices and applies them everywhere. Turning AI off works even if saving fails.
pub fn change_settings(
    backend: &dyn MailUiBackend,
    settings: AiSettings,
    cx: &mut App,
) -> Result<(), BackendError> {
    let saved = backend.save_ai_settings(&settings);
    if saved.is_ok() || !settings.enabled {
        adopt(settings, cx);
    }
    saved
}

fn adopt(next: AiSettings, cx: &mut App) {
    if settings(cx) == next {
        return;
    }
    let with_keys = |cx: &App| {
        [AiCapability::SidebarChat, AiCapability::ComposeAssist].map(|it| offers(it, cx))
    };
    let before = with_keys(cx);
    cx.set_global(AiFeatures(next));
    if with_keys(cx) != before {
        rebind_keys(cx);
        offer_ai_chat_in_menus(offers(AiCapability::SidebarChat, cx), cx);
    }
}

pub(crate) fn provider_name(kind: AiProviderKind) -> &'static str {
    match kind {
        AiProviderKind::ChatGptOAuth => "ChatGPT",
        AiProviderKind::ClaudeAgentCli => "Claude Code",
        AiProviderKind::AgyCli => "Google Antigravity",
        AiProviderKind::Anthropic => "Anthropic",
        AiProviderKind::OpenAiCompatible => "The AI server",
        AiProviderKind::Gemini => "Google Gemini",
    }
}

/// Why AI gave no answer, in words for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiProblem {
    pub message: SharedString,
    /// Whether the AI tab of Settings is the place to solve it.
    pub is_setup: bool,
}

impl From<&AiError> for AiProblem {
    fn from(err: &AiError) -> Self {
        let (message, is_setup) = match err {
            AiError::Disabled => ("AI is off. Turn it on in Settings.".to_string(), true),
            AiError::AuthRequired { provider, .. } => (sign_in_advice(*provider), true),
            AiError::RateLimited {
                provider,
                retry_after_secs,
                ..
            } => {
                let name = provider_name(*provider);
                let when = match retry_after_secs {
                    Some(1) => "in 1 second".to_string(),
                    Some(seconds) => format!("in {seconds} seconds"),
                    None => "in a few minutes".to_string(),
                };
                let message = format!("{name} allows no more requests for now. Try again {when}.");
                (message, false)
            }
            AiError::Timeout { provider } => {
                let name = provider_name(*provider);
                (format!("{name} took too long to answer. Try again."), false)
            }
            AiError::InvalidRequest(detail) => {
                let detail = brief(detail);
                (format!("Pigeon couldn't ask this: {detail}"), false)
            }
            AiError::ProviderHttp {
                provider,
                status: 404,
                ..
            } => {
                let name = provider_name(*provider);
                let message =
                    format!("{name} doesn't have this model. Choose another in Settings.");
                (message, true)
            }
            AiError::ProviderHttp {
                provider,
                status,
                detail,
            } => {
                let name = provider_name(*provider);
                let detail = brief(detail);
                (format!("{name} reported error {status}: {detail}"), false)
            }
            AiError::Transport { provider, .. } => {
                let name = provider_name(*provider);
                let message = match provider {
                    AiProviderKind::OpenAiCompatible => format!(
                        "{name} can't be reached. Check that it runs and that its address in \
                         Settings is right."
                    ),
                    _ => format!("{name} can't be reached. Check your connection and try again."),
                };
                (message, *provider == AiProviderKind::OpenAiCompatible)
            }
            AiError::CliNotFound { binary } => (
                format!("Pigeon can't find {binary}. Install it, or set its path in Settings."),
                true,
            ),
            AiError::Subprocess { detail } => {
                let detail = brief(detail);
                (format!("The command-line tool failed: {detail}"), false)
            }
            AiError::StructuredOutputInvalid { .. } => (
                "The model gave an answer that Pigeon can't use. Try again, or choose another \
                 model in Settings."
                    .to_string(),
                false,
            ),
            AiError::Cancelled => ("The request was stopped.".to_string(), false),
        };
        Self {
            message: message.into(),
            is_setup,
        }
    }
}

fn sign_in_advice(provider: AiProviderKind) -> String {
    match provider {
        AiProviderKind::ChatGptOAuth => "Sign in with ChatGPT in Settings.".to_string(),
        AiProviderKind::ClaudeAgentCli => {
            "Claude Code isn't signed in. Run claude in Terminal and sign in there.".to_string()
        }
        AiProviderKind::AgyCli => {
            "Google Antigravity isn't signed in. Run agy login in Terminal.".to_string()
        }
        AiProviderKind::Anthropic | AiProviderKind::OpenAiCompatible | AiProviderKind::Gemini => {
            let name = provider_name(provider);
            format!("{name} needs a valid API key. Check it in Settings.")
        }
    }
}

/// The first line of what a server or a tool said, cut to a length that fits a sentence.
fn brief(detail: &str) -> String {
    let line = detail.lines().find(|line| !line.trim().is_empty());
    let line = line.unwrap_or("no details").trim();
    match line.char_indices().nth(DETAIL_MAX_CHARS) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line.to_string(),
    }
}

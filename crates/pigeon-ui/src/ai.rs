use gpui::{App, Global, SharedString};
use pigeon_ai::{AiCapability, AiError, AiProviderConfig, AiProviderKind, AiSettings};

use crate::actions::{offer_ai_chat_in_menus, rebind_keys};
use crate::ai_provider_settings::Server;
use crate::bridge::{BackendError, MailUiBackend};
use crate::platform_text::host;

const DETAIL_MAX_CHARS: usize = 160;

/// What the user lets AI do, for every window. A window that observes this drops what was turned
/// off, and with it the requests that still run.
#[derive(Default)]
pub struct AiFeatures {
    settings: AiSettings,
    /// How often the user cleared the AI history. An open chat that sees this change is gone.
    history_clearings: usize,
}

impl Global for AiFeatures {}

pub(crate) fn settings(cx: &App) -> AiSettings {
    cx.try_global::<AiFeatures>()
        .map(|features| features.settings.clone())
        .unwrap_or_default()
}

pub fn offers(capability: AiCapability, cx: &App) -> bool {
    cx.try_global::<AiFeatures>()
        .is_some_and(|features| features.settings.is_capability_enabled(capability))
}

pub(crate) fn history_clearings(cx: &App) -> usize {
    cx.try_global::<AiFeatures>()
        .map_or(0, |features| features.history_clearings)
}

/// Empties the open chats, stops their answers and deletes their stored copies.
pub(crate) fn forget_chats(cx: &mut App) {
    cx.default_global::<AiFeatures>().history_clearings += 1;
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
    let settings = settings.normalized();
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
    cx.default_global::<AiFeatures>().settings = next;
    if with_keys(cx) != before {
        rebind_keys(cx);
        offer_ai_chat_in_menus(offers(AiCapability::SidebarChat, cx), cx);
    }
}

/// What the user calls the provider they chose. Many servers speak the protocol of OpenAI, so
/// only the settings tell which one it is.
pub(crate) fn provider_name(kind: AiProviderKind, chosen: &AiProviderConfig) -> SharedString {
    match kind {
        AiProviderKind::ChatGptOAuth => "ChatGPT".into(),
        AiProviderKind::ClaudeAgentCli => "Claude Code".into(),
        AiProviderKind::AgyCli => "Google Antigravity".into(),
        AiProviderKind::Anthropic => "Anthropic".into(),
        AiProviderKind::Gemini => "Google Gemini".into(),
        AiProviderKind::OpenAiCompatible => match Server::of(chosen) {
            Some(Server::Custom) => Server::host(chosen).unwrap_or("Your AI server".into()),
            Some(server) => server.label().into(),
            None => "Your AI server".into(),
        },
    }
}

/// Why AI gave no answer, in words for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiProblem {
    pub message: SharedString,
    /// Whether the AI tab of Settings is the place to solve it.
    pub is_setup: bool,
}

/// Explains why the chosen provider gave no answer.
pub(crate) fn problem(err: &AiError, cx: &App) -> AiProblem {
    AiProblem::new(err, &settings(cx).provider)
}

impl AiProblem {
    pub(crate) fn new(err: &AiError, chosen: &AiProviderConfig) -> Self {
        let name_of = |kind: &AiProviderKind| provider_name(*kind, chosen);
        let (message, is_setup) = match err {
            AiError::Disabled => ("AI is off. Turn it on in Settings.".to_string(), true),
            AiError::AuthRequired { provider, .. } => {
                (sign_in_advice(*provider, &name_of(provider)), true)
            }
            AiError::RateLimited {
                provider,
                retry_after_secs,
                ..
            } => {
                let name = name_of(provider);
                let when = match retry_after_secs {
                    Some(1) => "in 1 second".to_string(),
                    Some(seconds) => format!("in {seconds} seconds"),
                    None => "in a few minutes".to_string(),
                };
                let message = format!("{name} allows no more requests for now. Try again {when}.");
                (message, false)
            }
            AiError::Timeout { provider } => {
                let name = name_of(provider);
                (format!("{name} took too long to answer. Try again."), false)
            }
            AiError::InvalidRequest(detail) => {
                tracing::warn!(detail, "Pigeon could not make an AI request");
                let (message, is_setup) = explain_refusal(detail);
                (message.to_string(), is_setup)
            }
            AiError::ProviderHttp {
                provider,
                status,
                detail,
            } => {
                let name = name_of(provider);
                match status {
                    404 => (
                        format!("{name} doesn't have this model. Choose another in Settings."),
                        true,
                    ),
                    500.. => (
                        format!("{name} has a problem right now. Try again in a few minutes."),
                        false,
                    ),
                    _ => (
                        match readable(detail) {
                            Some(reason) => format!("{name} didn't accept the request: {reason}"),
                            None => format!(
                                "{name} didn't accept the request. Try again, or choose another \
                                 model in Settings."
                            ),
                        },
                        true,
                    ),
                }
            }
            AiError::Transport { provider, .. } => {
                let name = name_of(provider);
                match Server::of(chosen).filter(|_| *provider == chosen.kind()) {
                    Some(Server::Ollama | Server::LmStudio) => (
                        format!(
                            "{name} can't be reached. Open it on this {} and try again.",
                            host!(computer)
                        ),
                        false,
                    ),
                    Some(Server::Custom) => (
                        format!(
                            "{name} can't be reached. Check that it runs and that its address in \
                             Settings is right."
                        ),
                        true,
                    ),
                    Some(Server::OpenAi) | None => (
                        format!("{name} can't be reached. Check your connection and try again."),
                        false,
                    ),
                }
            }
            AiError::CliNotFound { binary } => (
                format!("Pigeon can't find {binary}. Install it, or set its path in Settings."),
                true,
            ),
            AiError::Subprocess { detail } => {
                tracing::warn!(detail, "a command-line AI tool failed");
                let name = name_of(&chosen.kind());
                let command = match chosen.kind() {
                    AiProviderKind::ClaudeAgentCli => Some("claude"),
                    AiProviderKind::AgyCli => Some("agy"),
                    _ => None,
                };
                let advice = match command {
                    Some(command) => format!("Run {command} in Terminal to see why."),
                    None => "Try again.".to_string(),
                };
                (format!("{name} stopped before it answered. {advice}"), true)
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

fn sign_in_advice(provider: AiProviderKind, name: &str) -> String {
    match provider {
        AiProviderKind::ChatGptOAuth => "Sign in with ChatGPT in Settings.".to_string(),
        AiProviderKind::ClaudeAgentCli => {
            format!("{name} isn't signed in. Run claude in Terminal and sign in there.")
        }
        AiProviderKind::AgyCli => format!("{name} isn't signed in. Run agy login in Terminal."),
        AiProviderKind::Anthropic | AiProviderKind::OpenAiCompatible | AiProviderKind::Gemini => {
            format!("{name} needs a valid API key. Check it in Settings.")
        }
    }
}

/// Why Pigeon could not even ask, and whether Settings can solve it. The detail is written for the
/// log, so only its subject is looked at.
fn explain_refusal(detail: &str) -> (&'static str, bool) {
    if detail.starts_with("credential ") {
        return (
            concat!(
                "Pigeon couldn't read the ",
                host!(vault),
                ". ",
                host!(unlock_it),
                " and try again."
            ),
            false,
        );
    }
    if detail.contains("base_url") {
        return (
            "The address of the AI server isn't valid. Check it in Settings.",
            true,
        );
    }
    if detail.contains("not found: ") || detail.contains("has no messages") {
        return ("This conversation is no longer in Pigeon.", false);
    }
    if detail.to_ascii_lowercase().contains("image") {
        return (
            "An image in this chat can't be used. AI Chat takes up to 4 PNG, JPEG, WebP, or GIF \
             images of up to 10 MB each.",
            false,
        );
    }
    ("Pigeon couldn't prepare the request. Try again.", false)
}

/// The first line of what a server said, cut to a length that fits a sentence. `None` for a page
/// or for data that only a program can read.
fn readable(detail: &str) -> Option<String> {
    let mut lines = detail.lines().map(str::trim);
    let line = lines.find(|line| !line.is_empty())?;
    if line.starts_with(['<', '{', '[']) {
        return None;
    }
    Some(match line.char_indices().nth(DETAIL_MAX_CHARS) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(err: AiError, chosen: &AiProviderConfig) -> String {
        AiProblem::new(&err, chosen).message.to_string()
    }

    fn unreachable(chosen: &AiProviderConfig) -> String {
        let err = AiError::Transport {
            provider: chosen.kind(),
            detail: "tcp connect error: os error 61".to_string(),
        };
        message(err, chosen)
    }

    #[test]
    fn a_problem_names_the_server_that_the_user_chose() {
        let custom = |base_url: &str| AiProviderConfig::OpenAiCompatible {
            base_url: base_url.to_string(),
            model: String::new(),
            credential_key: Some(pigeon_store::AI_CUSTOM_SERVER_SLOT.to_string()),
            requires_api_key: false,
        };
        for (chosen, name) in [
            (AiProviderConfig::openai("gpt"), "OpenAI"),
            (AiProviderConfig::ollama("llama"), "Ollama"),
            (AiProviderConfig::lm_studio("qwen"), "LM Studio"),
            (custom("https://llm.example.com/v1"), "llm.example.com"),
            (custom(""), "Your AI server"),
        ] {
            let text = unreachable(&chosen);
            assert!(
                text.starts_with(&format!("{name} can't be reached.")),
                "{text}"
            );
        }
    }

    #[test]
    fn what_went_wrong_inside_stays_out_of_the_message() {
        let claude = AiProviderConfig::claude_agent_cli();
        for detail in [
            "credential lookup failed: credential vault error: -25308",
            "store read failed: sqlite error: disk I/O error",
            "invalid openai_compatible base_url: relative URL without a base",
            "message not found: 0199",
            "host id error: sqlite error: disk I/O error",
        ] {
            let text = message(AiError::InvalidRequest(detail.to_string()), &claude);
            for word in ["error", "failed", "base_url", "0199", "sqlite"] {
                assert!(!text.contains(word), "{word} in {text}");
            }
        }
        let too_large = "image attachment exceeds the 10 MiB limit or is empty".to_string();
        let text = message(AiError::InvalidRequest(too_large), &claude);
        assert!(text.contains("image") && text.contains("10 MB"), "{text}");
        let crash = AiError::Subprocess {
            detail: "failed to spawn claude: No such file or directory (os error 2)".to_string(),
        };
        assert_eq!(
            message(crash, &claude),
            "Claude Code stopped before it answered. Run claude in Terminal to see why."
        );
    }

    #[test]
    fn a_server_explains_itself_only_in_words() {
        let openai = AiProviderConfig::openai("gpt");
        let refused = |detail: &str| {
            let err = AiError::ProviderHttp {
                provider: AiProviderKind::OpenAiCompatible,
                status: 400,
                detail: detail.to_string(),
            };
            message(err, &openai)
        };
        assert_eq!(
            refused("Your credit balance is too low."),
            "OpenAI didn't accept the request: Your credit balance is too low."
        );
        for page in ["<html><body>Bad Request</body></html>", "{\"code\":7}", ""] {
            assert_eq!(
                refused(page),
                "OpenAI didn't accept the request. Try again, or choose another model in Settings."
            );
        }
    }
}

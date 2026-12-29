use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::mpsc;

use crate::error::AiError;
use crate::provider::AiProvider;
use crate::settings::AiCapability;
use crate::tools::{
    PendingChatAction, PigeonToolCall, PigeonToolCatalog, PigeonToolExecutor,
    parse_pigeon_tool_call,
};
use crate::types::{
    ChatTranscriptMessage, ProviderToolTurnRequest, TokenUsage, ToolDefinition, ToolResultMessage,
};

pub const DEFAULT_MAX_TOOL_ROUNDS: usize = 8;

pub const DEFAULT_SIDEBAR_CHAT_SYSTEM_PROMPT: &str = "You are Pigeon's AI assistant in the right sidebar. Use read-only tools to inspect mail, attachments, calendars, and contacts as needed. Never claim an email was sent or calendar event was saved without user confirmation; use the draft/propose/triage tools so the user can review and confirm.";

#[derive(Clone, Debug, PartialEq)]
pub struct ChatTurnConfig {
    pub system_prompt: Option<String>,
    pub max_tool_rounds: usize,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub timeout_ms: Option<u64>,
    pub tools: Vec<ToolDefinition>,
}

impl Default for ChatTurnConfig {
    fn default() -> Self {
        Self {
            system_prompt: Some(DEFAULT_SIDEBAR_CHAT_SYSTEM_PROMPT.to_owned()),
            max_tool_rounds: DEFAULT_MAX_TOOL_ROUNDS,
            max_tokens: None,
            temperature: None,
            timeout_ms: None,
            tools: PigeonToolCatalog::definitions(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct AiChatSession {
    config: ChatTurnConfig,
    messages: Vec<ChatTranscriptMessage>,
    pending_actions: Vec<PendingChatAction>,
}

impl AiChatSession {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_config(config: ChatTurnConfig) -> Self {
        Self {
            config,
            messages: Vec::new(),
            pending_actions: Vec::new(),
        }
    }

    pub fn config(&self) -> &ChatTurnConfig {
        &self.config
    }

    pub fn config_mut(&mut self) -> &mut ChatTurnConfig {
        &mut self.config
    }

    pub fn messages(&self) -> &[ChatTranscriptMessage] {
        &self.messages
    }

    pub fn pending_actions(&self) -> &[PendingChatAction] {
        &self.pending_actions
    }

    pub fn clear_pending_actions(&mut self) {
        self.pending_actions.clear();
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTurnOutcome {
    pub assistant_text: String,
    pub tool_rounds_used: usize,
    pub pending_actions: Vec<PendingChatAction>,
    pub model: String,
    pub usage: TokenUsage,
    pub hit_max_tool_rounds: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatTurnEvent {
    AssistantTextDelta(String),
    ToolCallStarted {
        call_id: String,
        tool_name: String,
        arguments: serde_json::Value,
    },
    ToolCallFinished {
        call_id: String,
        tool_name: String,
        summary: String,
    },
    ActionProposed(PendingChatAction),
    Completed(ChatTurnOutcome),
}

pub(crate) async fn run_chat_turn_with_provider(
    provider: &dyn AiProvider,
    session: &mut AiChatSession,
    user_message: String,
    executor: Arc<dyn PigeonToolExecutor>,
    event_tx: Option<mpsc::Sender<ChatTurnEvent>>,
) -> Result<ChatTurnOutcome, AiError> {
    if user_message.trim().is_empty() {
        return Err(AiError::InvalidRequest(
            "chat user message must not be empty".to_owned(),
        ));
    }

    let max_rounds = session.config.max_tool_rounds;
    let mut working_messages = session.messages.clone();
    working_messages.push(ChatTranscriptMessage::User {
        content: user_message,
    });

    let mut turn_actions = Vec::new();
    let mut total_usage = TokenUsage::default();
    let mut last_model = String::new();
    let mut last_text = String::new();
    let mut tool_rounds_used = 0usize;
    let mut hit_max_tool_rounds = false;

    loop {
        let turn_req = ProviderToolTurnRequest {
            capability: AiCapability::SidebarChat,
            system_prompt: session.config.system_prompt.clone(),
            messages: working_messages.clone(),
            tools: session.config.tools.clone(),
            max_tokens: session.config.max_tokens,
            temperature: session.config.temperature,
            timeout_ms: session.config.timeout_ms,
        };

        let response = provider.complete_tool_turn(&turn_req).await?;
        accumulate_usage(&mut total_usage, response.usage);
        if !response.model.is_empty() {
            last_model = response.model;
        }
        if !response.text.is_empty() {
            last_text = response.text.clone();
        }

        if response.tool_calls.is_empty() {
            if !response.text.is_empty() {
                emit(
                    &event_tx,
                    ChatTurnEvent::AssistantTextDelta(response.text.clone()),
                )
                .await;
            }
            working_messages.push(ChatTranscriptMessage::Assistant {
                text: response.text.clone(),
                tool_calls: Vec::new(),
            });
            break;
        }

        if tool_rounds_used >= max_rounds {
            hit_max_tool_rounds = true;
            if !last_text.is_empty() {
                emit(
                    &event_tx,
                    ChatTurnEvent::AssistantTextDelta(last_text.clone()),
                )
                .await;
            }
            working_messages.push(ChatTranscriptMessage::Assistant {
                text: last_text.clone(),
                tool_calls: Vec::new(),
            });
            break;
        }

        let tool_calls = response.tool_calls;
        working_messages.push(ChatTranscriptMessage::Assistant {
            text: response.text,
            tool_calls: tool_calls.clone(),
        });

        for call in tool_calls {
            emit(
                &event_tx,
                ChatTurnEvent::ToolCallStarted {
                    call_id: call.call_id.clone(),
                    tool_name: call.name.clone(),
                    arguments: call.arguments.clone(),
                },
            )
            .await;

            let (result_msg, summary) = match parse_pigeon_tool_call(&call) {
                Ok(PigeonToolCall::Read(read_call)) => {
                    match executor.execute_read_tool(read_call).await {
                        Ok(content) => (
                            ToolResultMessage {
                                call_id: call.call_id.clone(),
                                tool_name: call.name.clone(),
                                content,
                                is_error: false,
                            },
                            "completed".to_owned(),
                        ),
                        Err(err_detail) => (
                            ToolResultMessage {
                                call_id: call.call_id.clone(),
                                tool_name: call.name.clone(),
                                content: json!({ "error": err_detail }),
                                is_error: true,
                            },
                            format!("error: {err_detail}"),
                        ),
                    }
                }
                Ok(PigeonToolCall::Action(action)) => {
                    turn_actions.push(action.clone());
                    emit(&event_tx, ChatTurnEvent::ActionProposed(action)).await;
                    (
                        ToolResultMessage {
                            call_id: call.call_id.clone(),
                            tool_name: call.name.clone(),
                            content: json!({
                                "status": "pending_user_confirmation",
                                "message": "Action queued for user confirmation in the Pigeon sidebar."
                            }),
                            is_error: false,
                        },
                        "queued for confirmation".to_owned(),
                    )
                }
                Err(parse_err) => (
                    ToolResultMessage {
                        call_id: call.call_id.clone(),
                        tool_name: call.name.clone(),
                        content: json!({ "error": parse_err }),
                        is_error: true,
                    },
                    format!("invalid arguments: {parse_err}"),
                ),
            };

            emit(
                &event_tx,
                ChatTurnEvent::ToolCallFinished {
                    call_id: call.call_id,
                    tool_name: call.name,
                    summary,
                },
            )
            .await;

            working_messages.push(ChatTranscriptMessage::ToolResult(result_msg));
        }

        tool_rounds_used += 1;
    }

    session.messages = working_messages;
    session.pending_actions.extend(turn_actions.iter().cloned());

    let outcome = ChatTurnOutcome {
        assistant_text: last_text,
        tool_rounds_used,
        pending_actions: turn_actions,
        model: last_model,
        usage: total_usage,
        hit_max_tool_rounds,
    };
    emit(&event_tx, ChatTurnEvent::Completed(outcome.clone())).await;
    Ok(outcome)
}

fn accumulate_usage(total: &mut TokenUsage, delta: TokenUsage) {
    if let Some(inp) = delta.input_tokens {
        total.input_tokens = Some(total.input_tokens.unwrap_or(0) + inp);
    }
    if let Some(out) = delta.output_tokens {
        total.output_tokens = Some(total.output_tokens.unwrap_or(0) + out);
    }
}

async fn emit(event_tx: &Option<mpsc::Sender<ChatTurnEvent>>, event: ChatTurnEvent) {
    if let Some(tx) = event_tx {
        let _ = tx.send(event).await;
    }
}

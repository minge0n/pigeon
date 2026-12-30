use async_trait::async_trait;
use futures::StreamExt;
use reqwest::Client;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;

use crate::error::AiError;
use crate::image_prepare::prepare_request_images_for_provider;
use crate::provider::AiProvider;
use crate::provider::http_common::{
    anthropic_model_rejects_temperature, build_http_client, map_http_error, map_reqwest_error,
    normalize_base_url, request_timeout,
};
use crate::provider::sse::SseParser;
use crate::secret::SecretString;
use crate::settings::AiProviderKind;
use crate::types::{
    AiRequest, AiResponse, AiRole, AiStream, AiStreamEvent, ChatTranscriptMessage,
    ProviderAvailability, ProviderToolTurnRequest, ProviderToolTurnResponse, TokenUsage,
    ToolCallRequest,
};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_ANTHROPIC_MAX_TOKENS: u32 = 16_384;

#[derive(Debug)]
pub struct AnthropicProvider {
    client: Client,
    base_url: String,
    model: String,
    api_key: SecretString,
}

impl AnthropicProvider {
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: SecretString,
    ) -> Result<Self, AiError> {
        if api_key.is_empty() {
            return Err(AiError::AuthRequired {
                provider: AiProviderKind::Anthropic,
                detail: "missing Anthropic API key".to_owned(),
            });
        }
        let base_url = normalize_base_url(&base_url.into(), AiProviderKind::Anthropic)?;
        let client = build_http_client(AiProviderKind::Anthropic)?;
        Ok(Self {
            client,
            base_url,
            model: model.into(),
            api_key,
        })
    }

    fn messages_url(&self) -> String {
        if self.base_url.ends_with("/v1") {
            format!("{}/messages", self.base_url)
        } else {
            format!("{}/v1/messages", self.base_url)
        }
    }

    fn models_url(&self) -> String {
        if self.base_url.ends_with("/v1") {
            format!("{}/models", self.base_url)
        } else {
            format!("{}/v1/models", self.base_url)
        }
    }

    fn build_payload(&self, request: &AiRequest, stream: bool) -> serde_json::Value {
        let mut system_parts = Vec::new();
        if let Some(sys) = &request.system_prompt {
            system_parts.push(sys.as_str());
        }

        let mut messages = Vec::with_capacity(request.messages.len());
        for msg in &request.messages {
            match msg.role {
                AiRole::System => system_parts.push(msg.content.as_str()),
                AiRole::User => messages.push(json!({ "role": "user", "content": msg.content })),
                AiRole::Assistant => {
                    messages.push(json!({ "role": "assistant", "content": msg.content }))
                }
            }
        }

        let mut body = json!({
            "model": self.model,
            "max_tokens": request.max_tokens.unwrap_or(DEFAULT_ANTHROPIC_MAX_TOKENS),
            "messages": messages,
            "stream": stream,
        });

        if !system_parts.is_empty() {
            body["system"] = json!(system_parts.join("\n\n"));
        }
        if let Some(temp) = request.temperature
            && !anthropic_model_rejects_temperature(&self.model)
        {
            body["temperature"] = json!(temp);
        }
        if let Some(schema) = &request.response_schema {
            body["output_config"] = json!({
                "format": {
                    "type": "json_schema",
                    "schema": ensure_closed_object_schema(&schema.schema),
                }
            });
        }

        body
    }

    fn build_tool_turn_payload(&self, request: &ProviderToolTurnRequest) -> serde_json::Value {
        let mut messages: Vec<serde_json::Value> = Vec::new();
        let mut pending_tool_results: Vec<serde_json::Value> = Vec::new();

        let flush_tool_results =
            |messages: &mut Vec<serde_json::Value>, pending: &mut Vec<serde_json::Value>| {
                if !pending.is_empty() {
                    messages.push(json!({
                        "role": "user",
                        "content": std::mem::take(pending),
                    }));
                }
            };

        for (idx, msg) in request.messages.iter().enumerate() {
            match msg {
                ChatTranscriptMessage::User { content } => {
                    flush_tool_results(&mut messages, &mut pending_tool_results);
                    let images = request.images_for_message(idx);
                    if images.is_empty() {
                        messages.push(json!({ "role": "user", "content": content }));
                    } else {
                        let mut blocks = Vec::with_capacity(images.len() + 1);
                        for img in images {
                            blocks.push(json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": img.media_type,
                                    "data": img.data_base64,
                                }
                            }));
                        }
                        if !content.is_empty() {
                            blocks.push(json!({ "type": "text", "text": content }));
                        }
                        messages.push(json!({ "role": "user", "content": blocks }));
                    }
                }
                ChatTranscriptMessage::Assistant { text, tool_calls } => {
                    flush_tool_results(&mut messages, &mut pending_tool_results);
                    let mut blocks = Vec::new();
                    if !text.is_empty() {
                        blocks.push(json!({ "type": "text", "text": text }));
                    }
                    for call in tool_calls {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call.call_id,
                            "name": call.name,
                            "input": call.arguments,
                        }));
                    }
                    if blocks.is_empty() {
                        blocks.push(json!({ "type": "text", "text": "..." }));
                    }
                    messages.push(json!({ "role": "assistant", "content": blocks }));
                }
                ChatTranscriptMessage::ToolResult(res) => {
                    let content_str =
                        serde_json::to_string(&res.content).unwrap_or_else(|_| "{}".to_owned());
                    pending_tool_results.push(json!({
                        "type": "tool_result",
                        "tool_use_id": res.call_id,
                        "content": content_str,
                        "is_error": res.is_error,
                    }));
                }
            }
        }
        flush_tool_results(&mut messages, &mut pending_tool_results);

        let tools: Vec<serde_json::Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.parameters,
                })
            })
            .collect();

        let mut body = json!({
            "model": self.model,
            "max_tokens": request.max_tokens.unwrap_or(DEFAULT_ANTHROPIC_MAX_TOKENS),
            "messages": messages,
            "tools": tools,
            "stream": false,
        });

        if let Some(sys) = &request.system_prompt
            && !sys.trim().is_empty()
        {
            body["system"] = json!(sys);
        }
        if let Some(temp) = request.temperature
            && !anthropic_model_rejects_temperature(&self.model)
        {
            body["temperature"] = json!(temp);
        }

        body
    }
}

#[async_trait]
impl AiProvider for AnthropicProvider {
    fn kind(&self) -> AiProviderKind {
        AiProviderKind::Anthropic
    }

    async fn complete(&self, request: &AiRequest) -> Result<AiResponse, AiError> {
        let payload = self.build_payload(request, false);
        let response = self
            .client
            .post(self.messages_url())
            .header("x-api-key", self.api_key.expose())
            .header("anthropic-version", ANTHROPIC_VERSION)
            .timeout(request_timeout(request.timeout_ms))
            .json(&payload)
            .send()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::Anthropic, err))?;

        if !response.status().is_success() {
            return Err(map_http_error(AiProviderKind::Anthropic, response).await);
        }

        let parsed: AnthropicResponse = response
            .json()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::Anthropic, err))?;

        let text = extract_anthropic_text(&parsed, request.response_schema.is_some())?;
        Ok(AiResponse {
            text,
            model: parsed.model.unwrap_or_else(|| self.model.clone()),
            usage: TokenUsage {
                input_tokens: parsed.usage.as_ref().and_then(|u| u.input_tokens),
                output_tokens: parsed.usage.as_ref().and_then(|u| u.output_tokens),
            },
            finish_reason: parsed.stop_reason,
        })
    }

    async fn stream(&self, request: &AiRequest) -> Result<AiStream, AiError> {
        let payload = self.build_payload(request, true);
        let response = self
            .client
            .post(self.messages_url())
            .header("x-api-key", self.api_key.expose())
            .header("anthropic-version", ANTHROPIC_VERSION)
            .timeout(request_timeout(request.timeout_ms))
            .json(&payload)
            .send()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::Anthropic, err))?;

        if !response.status().is_success() {
            return Err(map_http_error(AiProviderKind::Anthropic, response).await);
        }

        let (tx, rx) = mpsc::channel(32);
        let default_model = self.model.clone();
        let expects_structured = request.response_schema.is_some();
        let producer = tokio::spawn(async move {
            let mut bytes_stream = response.bytes_stream();
            let mut parser = SseParser::default();
            let mut accumulated = String::new();
            let mut model = default_model;
            let mut usage = TokenUsage::default();
            let mut finish_reason = None;

            while let Some(chunk_res) = bytes_stream.next().await {
                let bytes = match chunk_res {
                    Ok(b) => b,
                    Err(err) => {
                        let _ = tx
                            .send(AiStreamEvent::Error(map_reqwest_error(
                                AiProviderKind::Anthropic,
                                err,
                            )))
                            .await;
                        return;
                    }
                };
                for ev in parser.push(&bytes) {
                    if handle_anthropic_sse_event(
                        &ev.data,
                        &mut accumulated,
                        &mut model,
                        &mut usage,
                        &mut finish_reason,
                        &tx,
                    )
                    .await
                    {
                        return;
                    }
                }
            }

            if let Some(ev) = parser.finish()
                && handle_anthropic_sse_event(
                    &ev.data,
                    &mut accumulated,
                    &mut model,
                    &mut usage,
                    &mut finish_reason,
                    &tx,
                )
                .await
            {
                return;
            }

            if finish_reason.as_deref() == Some("max_tokens")
                && (expects_structured || accumulated.trim().is_empty())
            {
                let _ = tx
                    .send(AiStreamEvent::Error(AiError::StructuredOutputInvalid {
                        detail: "Anthropic response was truncated by the max_tokens limit"
                            .to_owned(),
                        raw_output: accumulated,
                    }))
                    .await;
                return;
            }

            let _ = tx
                .send(AiStreamEvent::Done(AiResponse {
                    text: accumulated,
                    model,
                    usage,
                    finish_reason,
                }))
                .await;
        });

        Ok(AiStream::from_channel(rx, Some(producer)))
    }

    async fn probe(&self) -> Result<ProviderAvailability, AiError> {
        let response = self
            .client
            .get(self.models_url())
            .header("x-api-key", self.api_key.expose())
            .header("anthropic-version", ANTHROPIC_VERSION)
            .timeout(request_timeout(Some(10_000)))
            .send()
            .await;

        match response {
            Ok(resp) if resp.status().is_success() => Ok(ProviderAvailability {
                available: true,
                authenticated: true,
                detail: None,
            }),
            Ok(resp) if matches!(resp.status().as_u16(), 401 | 403) => Ok(ProviderAvailability {
                available: true,
                authenticated: false,
                detail: Some("Anthropic API key rejected".to_owned()),
            }),
            Ok(resp) => Ok(ProviderAvailability {
                available: false,
                authenticated: false,
                detail: Some(format!("HTTP {}", resp.status().as_u16())),
            }),
            Err(err) => Ok(ProviderAvailability {
                available: false,
                authenticated: false,
                detail: Some(err.without_url().to_string()),
            }),
        }
    }

    async fn complete_tool_turn(
        &self,
        request: &ProviderToolTurnRequest,
    ) -> Result<ProviderToolTurnResponse, AiError> {
        let prepared =
            prepare_request_images_for_provider(AiProviderKind::Anthropic, request).await?;
        let payload = self.build_tool_turn_payload(prepared.as_ref());
        let response = self
            .client
            .post(self.messages_url())
            .header("x-api-key", self.api_key.expose())
            .header("anthropic-version", ANTHROPIC_VERSION)
            .timeout(request_timeout(request.timeout_ms))
            .json(&payload)
            .send()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::Anthropic, err))?;

        if !response.status().is_success() {
            return Err(map_http_error(AiProviderKind::Anthropic, response).await);
        }

        let parsed: AnthropicResponse = response
            .json()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::Anthropic, err))?;

        let mut text = String::new();
        let mut tool_calls = Vec::new();
        for (idx, block) in parsed.content.into_iter().enumerate() {
            match block {
                AnthropicBlock::Text { text: chunk } => text.push_str(&chunk),
                AnthropicBlock::ToolUse { id, name, input } => {
                    if let Some(tool_name) = name {
                        tool_calls.push(ToolCallRequest {
                            call_id: id.unwrap_or_else(|| format!("toolu_{idx}")),
                            name: tool_name,
                            arguments: input,
                            thought_signature: None,
                        });
                    }
                }
                AnthropicBlock::Other => {}
            }
        }

        if parsed.stop_reason.as_deref() == Some("max_tokens") {
            if !tool_calls.is_empty() {
                return Err(AiError::StructuredOutputInvalid {
                    detail: "Anthropic tool call was truncated by the max_tokens limit".to_owned(),
                    raw_output: text,
                });
            }
            if text.trim().is_empty() {
                return Err(AiError::StructuredOutputInvalid {
                    detail:
                        "Anthropic response reached max_tokens before producing a reply or tool call"
                            .to_owned(),
                    raw_output: String::new(),
                });
            }
        }

        Ok(ProviderToolTurnResponse {
            text,
            tool_calls,
            model: parsed.model.unwrap_or_else(|| self.model.clone()),
            usage: TokenUsage {
                input_tokens: parsed.usage.as_ref().and_then(|u| u.input_tokens),
                output_tokens: parsed.usage.as_ref().and_then(|u| u.output_tokens),
            },
            finish_reason: parsed.stop_reason,
        })
    }
}

async fn handle_anthropic_sse_event(
    data: &str,
    accumulated: &mut String,
    model: &mut String,
    usage: &mut TokenUsage,
    finish_reason: &mut Option<String>,
    tx: &mpsc::Sender<AiStreamEvent>,
) -> bool {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(data) else {
        return false;
    };
    match val.get("type").and_then(|v| v.as_str()) {
        Some("message_start") => {
            if let Some(m) = val.pointer("/message/model").and_then(|v| v.as_str()) {
                *model = m.to_owned();
            }
            if let Some(input) = val
                .pointer("/message/usage/input_tokens")
                .and_then(|v| v.as_u64())
            {
                usage.input_tokens = Some(input);
            }
        }
        Some("content_block_delta") => {
            let delta = val
                .pointer("/delta/text")
                .or_else(|| val.pointer("/delta/partial_json"))
                .and_then(|v| v.as_str());
            if let Some(chunk) = delta
                && !chunk.is_empty()
            {
                accumulated.push_str(chunk);
                if tx
                    .send(AiStreamEvent::Delta(chunk.to_owned()))
                    .await
                    .is_err()
                {
                    return true;
                }
            }
        }
        Some("message_delta") => {
            if let Some(reason) = val.pointer("/delta/stop_reason").and_then(|v| v.as_str()) {
                *finish_reason = Some(reason.to_owned());
            }
            if let Some(out) = val.pointer("/usage/output_tokens").and_then(|v| v.as_u64()) {
                usage.output_tokens = Some(out);
            }
        }
        Some("error") => {
            let detail = val
                .pointer("/error/message")
                .and_then(|v| v.as_str())
                .unwrap_or("Anthropic stream error")
                .to_owned();
            let _ = tx
                .send(AiStreamEvent::Error(AiError::ProviderHttp {
                    provider: AiProviderKind::Anthropic,
                    status: 500,
                    detail,
                }))
                .await;
            return true;
        }
        _ => {}
    }
    false
}

fn extract_anthropic_text(
    parsed: &AnthropicResponse,
    expects_structured: bool,
) -> Result<String, AiError> {
    let mut out = String::new();
    for block in &parsed.content {
        if let AnthropicBlock::Text { text } = block {
            out.push_str(text);
        }
    }

    if parsed.stop_reason.as_deref() == Some("max_tokens") {
        if expects_structured {
            return Err(AiError::StructuredOutputInvalid {
                detail: "Anthropic structured output was truncated by the max_tokens limit"
                    .to_owned(),
                raw_output: out,
            });
        }
        if out.trim().is_empty() {
            return Err(AiError::StructuredOutputInvalid {
                detail: "Anthropic response reached max_tokens before producing output text"
                    .to_owned(),
                raw_output: out,
            });
        }
    }

    if !out.is_empty() {
        return Ok(out);
    }

    if expects_structured
        && let Some(input) = parsed.content.iter().find_map(|block| match block {
            AnthropicBlock::ToolUse { input, .. } => Some(input),
            AnthropicBlock::Text { .. } | AnthropicBlock::Other => None,
        })
    {
        return serde_json::to_string(input).map_err(|err| AiError::StructuredOutputInvalid {
            detail: err.to_string(),
            raw_output: String::new(),
        });
    }

    Ok(out)
}

fn ensure_closed_object_schema(schema: &serde_json::Value) -> serde_json::Value {
    match schema {
        serde_json::Value::Object(map) => {
            let mut next = serde_json::Map::with_capacity(map.len() + 1);
            let mut is_object_schema = false;
            for (k, v) in map {
                if k == "type"
                    && (v.as_str() == Some("object")
                        || v.as_array()
                            .is_some_and(|arr| arr.iter().any(|t| t.as_str() == Some("object"))))
                {
                    is_object_schema = true;
                }
                let transformed = match k.as_str() {
                    "properties" => match v {
                        serde_json::Value::Object(props) => serde_json::Value::Object(
                            props
                                .iter()
                                .map(|(pk, pv)| (pk.clone(), ensure_closed_object_schema(pv)))
                                .collect(),
                        ),
                        other => other.clone(),
                    },
                    "items" => ensure_closed_object_schema(v),
                    "anyOf" | "oneOf" | "allOf" => match v {
                        serde_json::Value::Array(items) => serde_json::Value::Array(
                            items.iter().map(ensure_closed_object_schema).collect(),
                        ),
                        other => other.clone(),
                    },
                    _ => v.clone(),
                };
                next.insert(k.clone(), transformed);
            }
            if is_object_schema && !next.contains_key("additionalProperties") {
                next.insert("additionalProperties".to_owned(), json!(false));
            }
            serde_json::Value::Object(next)
        }
        other => other.clone(),
    }
}

#[derive(Deserialize)]
struct AnthropicResponse {
    model: Option<String>,
    stop_reason: Option<String>,
    #[serde(default)]
    content: Vec<AnthropicBlock>,
    usage: Option<AnthropicUsage>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicBlock {
    Text {
        text: String,
    },
    ToolUse {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        name: Option<String>,
        input: serde_json::Value,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct AnthropicUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

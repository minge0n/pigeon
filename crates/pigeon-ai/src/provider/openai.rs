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
    build_http_client, map_http_error, map_reqwest_error, normalize_base_url,
    openai_model_rejects_temperature, request_timeout,
};
use crate::provider::sse::SseParser;
use crate::secret::SecretString;
use crate::settings::AiProviderKind;
use crate::types::{
    AiRequest, AiResponse, AiRole, AiStream, AiStreamEvent, ChatTranscriptMessage,
    ProviderAvailability, ProviderToolTurnRequest, ProviderToolTurnResponse, TokenUsage,
    ToolCallRequest,
};

#[derive(Debug)]
pub struct OpenAiCompatibleProvider {
    client: Client,
    base_url: String,
    model: String,
    api_key: Option<SecretString>,
}

impl OpenAiCompatibleProvider {
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<SecretString>,
    ) -> Result<Self, AiError> {
        let base_url = normalize_base_url(&base_url.into(), AiProviderKind::OpenAiCompatible)?;
        let client = build_http_client(AiProviderKind::OpenAiCompatible)?;
        let api_key = api_key.filter(|key| !key.is_empty());
        Ok(Self {
            client,
            base_url,
            model: model.into(),
            api_key,
        })
    }

    fn completions_url(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }

    fn models_url(&self) -> String {
        format!("{}/models", self.base_url)
    }

    fn build_payload(&self, request: &AiRequest, stream: bool) -> serde_json::Value {
        let mut messages = Vec::with_capacity(request.messages.len() + 1);
        if let Some(system) = &request.system_prompt {
            messages.push(json!({ "role": "system", "content": system }));
        }
        for msg in &request.messages {
            let role = match msg.role {
                AiRole::System => "system",
                AiRole::User => "user",
                AiRole::Assistant => "assistant",
            };
            messages.push(json!({ "role": role, "content": msg.content }));
        }

        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "stream": stream,
        });
        if let Some(max_tokens) = request.max_tokens {
            body["max_tokens"] = json!(max_tokens);
        }
        if let Some(temp) = request.temperature
            && !openai_model_rejects_temperature(&self.model)
        {
            body["temperature"] = json!(temp);
        }
        if let Some(schema) = &request.response_schema {
            body["response_format"] = json!({
                "type": "json_schema",
                "json_schema": {
                    "name": schema.name,
                    "strict": schema.strict,
                    "schema": schema.schema,
                }
            });
        }
        body
    }

    fn build_tool_turn_payload(&self, request: &ProviderToolTurnRequest) -> serde_json::Value {
        let mut messages = Vec::new();
        if let Some(sys) = &request.system_prompt
            && !sys.trim().is_empty()
        {
            messages.push(json!({ "role": "system", "content": sys }));
        }
        for (idx, msg) in request.messages.iter().enumerate() {
            match msg {
                ChatTranscriptMessage::User { content } => {
                    let images = request.images_for_message(idx);
                    if images.is_empty() {
                        messages.push(json!({ "role": "user", "content": content }));
                    } else {
                        let mut parts = Vec::with_capacity(images.len() + 1);
                        if !content.is_empty() {
                            parts.push(json!({ "type": "text", "text": content }));
                        }
                        for img in images {
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": {
                                    "url": img.data_url(),
                                }
                            }));
                        }
                        messages.push(json!({ "role": "user", "content": parts }));
                    }
                }
                ChatTranscriptMessage::Assistant { text, tool_calls } => {
                    if tool_calls.is_empty() {
                        messages.push(json!({ "role": "assistant", "content": text }));
                    } else {
                        let calls: Vec<serde_json::Value> = tool_calls
                            .iter()
                            .map(|call| {
                                let args_str = serde_json::to_string(&call.arguments)
                                    .unwrap_or_else(|_| "{}".to_owned());
                                json!({
                                    "id": call.call_id,
                                    "type": "function",
                                    "function": {
                                        "name": call.name,
                                        "arguments": args_str,
                                    }
                                })
                            })
                            .collect();
                        let content = if text.is_empty() {
                            serde_json::Value::Null
                        } else {
                            json!(text)
                        };
                        messages.push(json!({
                            "role": "assistant",
                            "content": content,
                            "tool_calls": calls,
                        }));
                    }
                }
                ChatTranscriptMessage::ToolResult(res) => {
                    let content =
                        serde_json::to_string(&res.content).unwrap_or_else(|_| "{}".to_owned());
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": res.call_id,
                        "content": content,
                    }));
                }
            }
        }

        let tools: Vec<serde_json::Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    }
                })
            })
            .collect();

        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "tools": tools,
            "stream": false,
        });
        if let Some(max_tokens) = request.max_tokens {
            body["max_tokens"] = json!(max_tokens);
        }
        if let Some(temp) = request.temperature
            && !openai_model_rejects_temperature(&self.model)
        {
            body["temperature"] = json!(temp);
        }
        body
    }

    fn apply_auth(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(key) => builder.bearer_auth(key.expose()),
            None => builder,
        }
    }
}

#[async_trait]
impl AiProvider for OpenAiCompatibleProvider {
    fn kind(&self) -> AiProviderKind {
        AiProviderKind::OpenAiCompatible
    }

    async fn complete(&self, request: &AiRequest) -> Result<AiResponse, AiError> {
        let payload = self.build_payload(request, false);
        let req_builder = self
            .apply_auth(self.client.post(self.completions_url()))
            .timeout(request_timeout(request.timeout_ms))
            .json(&payload);

        let response = req_builder
            .send()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::OpenAiCompatible, err))?;

        if !response.status().is_success() {
            return Err(map_http_error(AiProviderKind::OpenAiCompatible, response).await);
        }

        let parsed: OpenAiResponse = response
            .json()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::OpenAiCompatible, err))?;

        let first = parsed.choices.into_iter().next();
        let (text, finish_reason) = match first {
            Some(choice) => (
                choice.message.content.unwrap_or_default(),
                choice.finish_reason,
            ),
            None => (String::new(), None),
        };

        Ok(AiResponse {
            text,
            model: parsed.model.unwrap_or_else(|| self.model.clone()),
            usage: TokenUsage {
                input_tokens: parsed.usage.as_ref().and_then(|u| u.prompt_tokens),
                output_tokens: parsed.usage.as_ref().and_then(|u| u.completion_tokens),
            },
            finish_reason,
        })
    }

    async fn stream(&self, request: &AiRequest) -> Result<AiStream, AiError> {
        let payload = self.build_payload(request, true);
        let req_builder = self
            .apply_auth(self.client.post(self.completions_url()))
            .timeout(request_timeout(request.timeout_ms))
            .json(&payload);

        let response = req_builder
            .send()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::OpenAiCompatible, err))?;

        if !response.status().is_success() {
            return Err(map_http_error(AiProviderKind::OpenAiCompatible, response).await);
        }

        let (tx, rx) = mpsc::channel(32);
        let default_model = self.model.clone();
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
                                AiProviderKind::OpenAiCompatible,
                                err,
                            )))
                            .await;
                        return;
                    }
                };
                for ev in parser.push(&bytes) {
                    if ev.data.trim() == "[DONE]" {
                        let _ = tx
                            .send(AiStreamEvent::Done(AiResponse {
                                text: accumulated,
                                model,
                                usage,
                                finish_reason,
                            }))
                            .await;
                        return;
                    }
                    if handle_openai_chunk(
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
                && ev.data.trim() != "[DONE]"
                && handle_openai_chunk(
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
            .apply_auth(self.client.get(self.models_url()))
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
                detail: Some("API key rejected".to_owned()),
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
            prepare_request_images_for_provider(AiProviderKind::OpenAiCompatible, request).await?;
        let payload = self.build_tool_turn_payload(prepared.as_ref());
        let req_builder = self
            .apply_auth(self.client.post(self.completions_url()))
            .timeout(request_timeout(request.timeout_ms))
            .json(&payload);

        let response = req_builder
            .send()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::OpenAiCompatible, err))?;

        if !response.status().is_success() {
            return Err(map_http_error(AiProviderKind::OpenAiCompatible, response).await);
        }

        let parsed: OpenAiResponse = response
            .json()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::OpenAiCompatible, err))?;

        let first = parsed.choices.into_iter().next();
        let (text, tool_calls, finish_reason) = match first {
            Some(choice) => {
                let calls = choice
                    .message
                    .tool_calls
                    .into_iter()
                    .enumerate()
                    .map(|(idx, tc)| {
                        let arguments = serde_json::from_str(&tc.function.arguments)
                            .unwrap_or_else(|_| json!({}));
                        ToolCallRequest {
                            call_id: tc.id.unwrap_or_else(|| format!("call_{idx}")),
                            name: tc.function.name,
                            arguments,
                            thought_signature: None,
                        }
                    })
                    .collect();
                (
                    choice.message.content.unwrap_or_default(),
                    calls,
                    choice.finish_reason,
                )
            }
            None => (String::new(), Vec::new(), None),
        };

        Ok(ProviderToolTurnResponse {
            text,
            tool_calls,
            model: parsed.model.unwrap_or_else(|| self.model.clone()),
            usage: TokenUsage {
                input_tokens: parsed.usage.as_ref().and_then(|u| u.prompt_tokens),
                output_tokens: parsed.usage.as_ref().and_then(|u| u.completion_tokens),
            },
            finish_reason,
        })
    }
}

async fn handle_openai_chunk(
    data: &str,
    accumulated: &mut String,
    model: &mut String,
    usage: &mut TokenUsage,
    finish_reason: &mut Option<String>,
    tx: &mpsc::Sender<AiStreamEvent>,
) -> bool {
    let Ok(chunk) = serde_json::from_str::<OpenAiStreamChunk>(data) else {
        return false;
    };
    if let Some(m) = chunk.model {
        *model = m;
    }
    if let Some(u) = chunk.usage {
        if u.prompt_tokens.is_some() {
            usage.input_tokens = u.prompt_tokens;
        }
        if u.completion_tokens.is_some() {
            usage.output_tokens = u.completion_tokens;
        }
    }
    if let Some(choice) = chunk.choices.into_iter().next() {
        if let Some(reason) = choice.finish_reason {
            *finish_reason = Some(reason);
        }
        if let Some(content) = choice.delta.and_then(|d| d.content)
            && !content.is_empty()
        {
            accumulated.push_str(&content);
            if tx.send(AiStreamEvent::Delta(content)).await.is_err() {
                return true;
            }
        }
    }
    false
}

#[derive(Deserialize)]
struct OpenAiResponse {
    model: Option<String>,
    #[serde(default)]
    choices: Vec<OpenAiChoice>,
    usage: Option<OpenAiUsage>,
}

#[derive(Deserialize)]
struct OpenAiChoice {
    message: OpenAiChoiceMessage,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct OpenAiChoiceMessage {
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<OpenAiToolCall>,
}

#[derive(Deserialize)]
struct OpenAiToolCall {
    id: Option<String>,
    function: OpenAiToolFunction,
}

#[derive(Deserialize)]
struct OpenAiToolFunction {
    name: String,
    #[serde(default)]
    arguments: String,
}

#[derive(Deserialize)]
struct OpenAiStreamChunk {
    model: Option<String>,
    #[serde(default)]
    choices: Vec<OpenAiStreamChoice>,
    usage: Option<OpenAiUsage>,
}

#[derive(Deserialize)]
struct OpenAiStreamChoice {
    delta: Option<OpenAiDelta>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct OpenAiDelta {
    content: Option<String>,
}

#[derive(Deserialize)]
struct OpenAiUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
}

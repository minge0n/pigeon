use std::sync::atomic::{AtomicU64, Ordering};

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
    build_http_client, map_http_error, map_reqwest_error, normalize_base_url, request_timeout,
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
pub struct GeminiProvider {
    client: Client,
    base_url: String,
    model: String,
    api_key: SecretString,
}

impl GeminiProvider {
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: SecretString,
    ) -> Result<Self, AiError> {
        if api_key.is_empty() {
            return Err(AiError::AuthRequired {
                provider: AiProviderKind::Gemini,
                detail: "missing Gemini API key".to_owned(),
            });
        }
        let base_url = normalize_base_url(&base_url.into(), AiProviderKind::Gemini)?;
        let client = build_http_client(AiProviderKind::Gemini)?;
        Ok(Self {
            client,
            base_url,
            model: model.into(),
            api_key,
        })
    }

    fn generate_url(&self) -> String {
        format!("{}/models/{}:generateContent", self.base_url, self.model)
    }

    fn stream_url(&self) -> String {
        format!(
            "{}/models/{}:streamGenerateContent?alt=sse",
            self.base_url, self.model
        )
    }

    fn model_info_url(&self) -> String {
        format!("{}/models/{}", self.base_url, self.model)
    }

    fn build_payload(&self, request: &AiRequest) -> serde_json::Value {
        let mut system_parts = Vec::new();
        if let Some(sys) = &request.system_prompt {
            system_parts.push(sys.as_str());
        }

        let mut contents = Vec::with_capacity(request.messages.len());
        for msg in &request.messages {
            match msg.role {
                AiRole::System => system_parts.push(msg.content.as_str()),
                AiRole::User => contents.push(json!({
                    "role": "user",
                    "parts": [{ "text": msg.content }]
                })),
                AiRole::Assistant => contents.push(json!({
                    "role": "model",
                    "parts": [{ "text": msg.content }]
                })),
            }
        }

        let mut body = json!({ "contents": contents });
        if !system_parts.is_empty() {
            body["systemInstruction"] = json!({
                "parts": [{ "text": system_parts.join("\n\n") }]
            });
        }

        let mut gen_config = serde_json::Map::new();
        if let Some(max_tokens) = request.max_tokens {
            gen_config.insert("maxOutputTokens".to_owned(), json!(max_tokens));
        }
        if let Some(temp) = request.temperature {
            gen_config.insert("temperature".to_owned(), json!(temp));
        }
        if let Some(schema) = &request.response_schema {
            gen_config.insert("responseMimeType".to_owned(), json!("application/json"));
            gen_config.insert("responseJsonSchema".to_owned(), schema.schema.clone());
        }
        if !gen_config.is_empty() {
            body["generationConfig"] = serde_json::Value::Object(gen_config);
        }

        body
    }

    fn build_tool_turn_payload(&self, request: &ProviderToolTurnRequest) -> serde_json::Value {
        let mut contents: Vec<serde_json::Value> = Vec::new();
        let mut pending_responses: Vec<serde_json::Value> = Vec::new();

        let flush_responses = |contents: &mut Vec<serde_json::Value>,
                               pending: &mut Vec<serde_json::Value>| {
            if !pending.is_empty() {
                contents.push(json!({
                    "role": "user",
                    "parts": std::mem::take(pending),
                }));
            }
        };

        for (idx, msg) in request.messages.iter().enumerate() {
            match msg {
                ChatTranscriptMessage::User { content } => {
                    flush_responses(&mut contents, &mut pending_responses);
                    let images = request.images_for_message(idx);
                    let mut parts = Vec::with_capacity(images.len() + 1);
                    if !content.is_empty() || images.is_empty() {
                        parts.push(json!({ "text": content }));
                    }
                    for img in images {
                        parts.push(json!({
                            "inlineData": {
                                "mimeType": img.media_type,
                                "data": img.data_base64,
                            }
                        }));
                    }
                    contents.push(json!({
                        "role": "user",
                        "parts": parts,
                    }));
                }
                ChatTranscriptMessage::Assistant { text, tool_calls } => {
                    flush_responses(&mut contents, &mut pending_responses);
                    let mut parts = Vec::new();
                    if !text.is_empty() {
                        parts.push(json!({ "text": text }));
                    }
                    for call in tool_calls {
                        let mut part = json!({
                            "functionCall": {
                                "name": call.name,
                                "args": call.arguments,
                            }
                        });
                        if let Some(sig) = &call.thought_signature {
                            part["thoughtSignature"] = json!(sig);
                        }
                        parts.push(part);
                    }
                    if parts.is_empty() {
                        parts.push(json!({ "text": "..." }));
                    }
                    contents.push(json!({
                        "role": "model",
                        "parts": parts,
                    }));
                }
                ChatTranscriptMessage::ToolResult(res) => {
                    pending_responses.push(json!({
                        "functionResponse": {
                            "name": res.tool_name,
                            "response": {
                                "call_id": res.call_id,
                                "is_error": res.is_error,
                                "result": res.content,
                            }
                        }
                    }));
                }
            }
        }
        flush_responses(&mut contents, &mut pending_responses);

        let declarations: Vec<serde_json::Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parametersJsonSchema": tool.parameters,
                })
            })
            .collect();

        let mut body = json!({
            "contents": contents,
            "tools": [{ "functionDeclarations": declarations }],
        });

        if let Some(sys) = &request.system_prompt
            && !sys.trim().is_empty()
        {
            body["systemInstruction"] = json!({
                "parts": [{ "text": sys }]
            });
        }

        let mut gen_config = serde_json::Map::new();
        if let Some(max_tokens) = request.max_tokens {
            gen_config.insert("maxOutputTokens".to_owned(), json!(max_tokens));
        }
        if let Some(temp) = request.temperature {
            gen_config.insert("temperature".to_owned(), json!(temp));
        }
        if !gen_config.is_empty() {
            body["generationConfig"] = serde_json::Value::Object(gen_config);
        }

        body
    }
}

#[async_trait]
impl AiProvider for GeminiProvider {
    fn kind(&self) -> AiProviderKind {
        AiProviderKind::Gemini
    }

    async fn complete(&self, request: &AiRequest) -> Result<AiResponse, AiError> {
        let payload = self.build_payload(request);
        let response = self
            .client
            .post(self.generate_url())
            .header("x-goog-api-key", self.api_key.expose())
            .timeout(request_timeout(request.timeout_ms))
            .json(&payload)
            .send()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::Gemini, err))?;

        if !response.status().is_success() {
            return Err(map_http_error(AiProviderKind::Gemini, response).await);
        }

        let parsed: GeminiResponse = response
            .json()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::Gemini, err))?;

        let (text, finish_reason) = extract_gemini_candidate(&parsed);
        Ok(AiResponse {
            text,
            model: self.model.clone(),
            usage: TokenUsage {
                input_tokens: parsed
                    .usage_metadata
                    .as_ref()
                    .and_then(|u| u.prompt_token_count),
                output_tokens: parsed
                    .usage_metadata
                    .as_ref()
                    .and_then(|u| u.candidates_token_count),
            },
            finish_reason,
        })
    }

    async fn stream(&self, request: &AiRequest) -> Result<AiStream, AiError> {
        let payload = self.build_payload(request);
        let response = self
            .client
            .post(self.stream_url())
            .header("x-goog-api-key", self.api_key.expose())
            .timeout(request_timeout(request.timeout_ms))
            .json(&payload)
            .send()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::Gemini, err))?;

        if !response.status().is_success() {
            return Err(map_http_error(AiProviderKind::Gemini, response).await);
        }

        let (tx, rx) = mpsc::channel(32);
        let model = self.model.clone();
        let producer = tokio::spawn(async move {
            let mut bytes_stream = response.bytes_stream();
            let mut parser = SseParser::default();
            let mut accumulated = String::new();
            let mut usage = TokenUsage::default();
            let mut finish_reason = None;

            while let Some(chunk_res) = bytes_stream.next().await {
                let bytes = match chunk_res {
                    Ok(b) => b,
                    Err(err) => {
                        let _ = tx
                            .send(AiStreamEvent::Error(map_reqwest_error(
                                AiProviderKind::Gemini,
                                err,
                            )))
                            .await;
                        return;
                    }
                };
                for ev in parser.push(&bytes) {
                    if handle_gemini_chunk(
                        &ev.data,
                        &mut accumulated,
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
                && handle_gemini_chunk(
                    &ev.data,
                    &mut accumulated,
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
            .client
            .get(self.model_info_url())
            .header("x-goog-api-key", self.api_key.expose())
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
                detail: Some("Gemini API key rejected".to_owned()),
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
        let prepared = prepare_request_images_for_provider(AiProviderKind::Gemini, request).await?;
        let payload = self.build_tool_turn_payload(prepared.as_ref());
        let response = self
            .client
            .post(self.generate_url())
            .header("x-goog-api-key", self.api_key.expose())
            .timeout(request_timeout(request.timeout_ms))
            .json(&payload)
            .send()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::Gemini, err))?;

        if !response.status().is_success() {
            return Err(map_http_error(AiProviderKind::Gemini, response).await);
        }

        let parsed: GeminiResponse = response
            .json()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::Gemini, err))?;

        let (text, tool_calls, finish_reason) = extract_gemini_tool_candidate(&parsed);
        Ok(ProviderToolTurnResponse {
            text,
            tool_calls,
            model: self.model.clone(),
            usage: TokenUsage {
                input_tokens: parsed
                    .usage_metadata
                    .as_ref()
                    .and_then(|u| u.prompt_token_count),
                output_tokens: parsed
                    .usage_metadata
                    .as_ref()
                    .and_then(|u| u.candidates_token_count),
            },
            finish_reason,
        })
    }
}

async fn handle_gemini_chunk(
    data: &str,
    accumulated: &mut String,
    usage: &mut TokenUsage,
    finish_reason: &mut Option<String>,
    tx: &mpsc::Sender<AiStreamEvent>,
) -> bool {
    let Ok(parsed) = serde_json::from_str::<GeminiResponse>(data) else {
        return false;
    };
    if let Some(meta) = &parsed.usage_metadata {
        if meta.prompt_token_count.is_some() {
            usage.input_tokens = meta.prompt_token_count;
        }
        if meta.candidates_token_count.is_some() {
            usage.output_tokens = meta.candidates_token_count;
        }
    }
    let (chunk_text, reason) = extract_gemini_candidate(&parsed);
    if reason.is_some() {
        *finish_reason = reason;
    }
    if !chunk_text.is_empty() {
        accumulated.push_str(&chunk_text);
        if tx.send(AiStreamEvent::Delta(chunk_text)).await.is_err() {
            return true;
        }
    }
    false
}

fn extract_gemini_candidate(parsed: &GeminiResponse) -> (String, Option<String>) {
    let (text, _calls, reason) = extract_gemini_tool_candidate(parsed);
    (text, reason)
}

static GEMINI_CALL_SEQ: AtomicU64 = AtomicU64::new(1);

fn extract_gemini_tool_candidate(
    parsed: &GeminiResponse,
) -> (String, Vec<ToolCallRequest>, Option<String>) {
    let Some(candidate) = parsed.candidates.first() else {
        return (String::new(), Vec::new(), None);
    };
    let mut text = String::new();
    let mut calls = Vec::new();
    let mut turn_seq = None;
    if let Some(content) = &candidate.content {
        for (idx, part) in content.parts.iter().enumerate() {
            if let Some(segment) = &part.text {
                text.push_str(segment);
            }
            if let Some(fc) = &part.function_call {
                let seq = *turn_seq
                    .get_or_insert_with(|| GEMINI_CALL_SEQ.fetch_add(1, Ordering::Relaxed));
                calls.push(ToolCallRequest {
                    call_id: format!("gemini_call_{seq}_{}", idx + 1),
                    name: fc.name.clone(),
                    arguments: fc.args.clone().unwrap_or_else(|| json!({})),
                    thought_signature: part.thought_signature.clone(),
                });
            }
        }
    }
    (text, calls, candidate.finish_reason.clone())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiResponse {
    #[serde(default)]
    candidates: Vec<GeminiCandidate>,
    usage_metadata: Option<GeminiUsageMetadata>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiCandidate {
    content: Option<GeminiContent>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct GeminiContent {
    #[serde(default)]
    parts: Vec<GeminiPart>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiPart {
    text: Option<String>,
    function_call: Option<GeminiFunctionCall>,
    #[serde(rename = "thoughtSignature", default)]
    thought_signature: Option<String>,
}

#[derive(Deserialize)]
struct GeminiFunctionCall {
    name: String,
    args: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiUsageMetadata {
    prompt_token_count: Option<u64>,
    candidates_token_count: Option<u64>,
}

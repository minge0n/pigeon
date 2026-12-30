use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::error::AiError;
use crate::settings::AiCapability;

pub const MAX_CHAT_IMAGE_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_CHAT_IMAGES_PER_TURN: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatImageAttachment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    pub media_type: String,
    pub data_base64: String,
}

impl ChatImageAttachment {
    pub fn from_bytes(
        filename: Option<String>,
        media_type: &str,
        bytes: &[u8],
    ) -> Result<Self, AiError> {
        let normalized_mime = validate_image_bytes(media_type, bytes)?;
        let clean_name = filename
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());
        Ok(Self {
            filename: clean_name,
            media_type: normalized_mime.to_owned(),
            data_base64: BASE64_STANDARD.encode(bytes),
        })
    }

    pub fn validate(&self) -> Result<usize, AiError> {
        let normalized_mime = normalize_supported_image_mime(&self.media_type)?;
        let max_b64_len = MAX_CHAT_IMAGE_BYTES.div_ceil(3) * 4 + 4;
        if self.data_base64.is_empty() || self.data_base64.len() > max_b64_len {
            return Err(AiError::InvalidRequest(format!(
                "image attachment exceeds the {} MiB limit or is empty",
                MAX_CHAT_IMAGE_BYTES / (1024 * 1024)
            )));
        }
        let decoded = BASE64_STANDARD
            .decode(self.data_base64.as_bytes())
            .map_err(|err| {
                AiError::InvalidRequest(format!("invalid base64 image attachment: {err}"))
            })?;
        validate_image_bytes(normalized_mime, &decoded)?;
        Ok(decoded.len())
    }

    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data_base64)
    }
}

pub fn validate_chat_images(images: &[ChatImageAttachment]) -> Result<(), AiError> {
    if images.len() > MAX_CHAT_IMAGES_PER_TURN {
        return Err(AiError::InvalidRequest(format!(
            "at most {MAX_CHAT_IMAGES_PER_TURN} images can be attached per message (got {})",
            images.len()
        )));
    }
    for image in images {
        image.validate()?;
    }
    Ok(())
}

fn normalize_supported_image_mime(raw: &str) -> Result<&'static str, AiError> {
    let base = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/png" => Ok("image/png"),
        "image/jpeg" | "image/jpg" => Ok("image/jpeg"),
        "image/webp" => Ok("image/webp"),
        "image/gif" => Ok("image/gif"),
        "image/svg+xml" | "image/svg" => Err(AiError::InvalidRequest(
            "SVG images are not supported; attach PNG, JPEG, WebP, or GIF".to_owned(),
        )),
        other => Err(AiError::InvalidRequest(format!(
            "unsupported image media type '{other}'; attach PNG, JPEG, WebP, or GIF"
        ))),
    }
}

fn detect_raster_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

fn validate_image_bytes(media_type: &str, bytes: &[u8]) -> Result<&'static str, AiError> {
    if bytes.is_empty() {
        return Err(AiError::InvalidRequest(
            "image attachment must not be empty".to_owned(),
        ));
    }
    if bytes.len() > MAX_CHAT_IMAGE_BYTES {
        return Err(AiError::InvalidRequest(format!(
            "image attachment exceeds the {} MiB limit ({} bytes)",
            MAX_CHAT_IMAGE_BYTES / (1024 * 1024),
            bytes.len()
        )));
    }
    let expected_mime = normalize_supported_image_mime(media_type)?;
    let Some(detected_mime) = detect_raster_image_mime(bytes) else {
        return Err(AiError::InvalidRequest(
            "image bytes do not match a valid PNG, JPEG, WebP, or GIF header".to_owned(),
        ));
    };
    if detected_mime != expected_mime {
        return Err(AiError::InvalidRequest(format!(
            "image media type '{expected_mime}' does not match detected format '{detected_mime}'"
        )));
    }
    Ok(detected_mime)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiRole {
    System,
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiMessage {
    pub role: AiRole,
    pub content: String,
}

impl AiMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: AiRole::User,
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: AiRole::Assistant,
            content: content.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonSchemaSpec {
    pub name: String,
    pub description: Option<String>,
    pub schema: serde_json::Value,
    pub strict: bool,
}

impl JsonSchemaSpec {
    pub fn new(name: impl Into<String>, schema: serde_json::Value) -> Self {
        Self {
            name: name.into(),
            description: None,
            schema,
            strict: true,
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AiRequest {
    pub capability: AiCapability,
    pub system_prompt: Option<String>,
    pub messages: Vec<AiMessage>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub response_schema: Option<JsonSchemaSpec>,
    pub timeout_ms: Option<u64>,
    pub(crate) skip_output_language: bool,
}

impl AiRequest {
    pub fn new(capability: AiCapability, messages: Vec<AiMessage>) -> Self {
        Self {
            capability,
            system_prompt: None,
            messages,
            max_tokens: None,
            temperature: None,
            response_schema: None,
            timeout_ms: None,
            skip_output_language: false,
        }
    }

    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    pub fn with_response_schema(mut self, schema: JsonSchemaSpec) -> Self {
        self.response_schema = Some(schema);
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiResponse {
    pub text: String,
    pub model: String,
    pub usage: TokenUsage,
    pub finish_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StructuredAiResponse<T> {
    pub value: T,
    pub raw: AiResponse,
}

#[derive(Debug)]
pub enum AiStreamEvent {
    Delta(String),
    Done(AiResponse),
    Error(AiError),
}

pub struct AiStream {
    rx: mpsc::Receiver<AiStreamEvent>,
    producer: Option<JoinHandle<()>>,
}

impl AiStream {
    pub fn from_channel(
        rx: mpsc::Receiver<AiStreamEvent>,
        producer: Option<JoinHandle<()>>,
    ) -> Self {
        Self { rx, producer }
    }

    pub async fn recv(&mut self) -> Option<AiStreamEvent> {
        self.rx.recv().await
    }

    pub fn cancel(&mut self) {
        self.rx.close();
        if let Some(handle) = self.producer.take() {
            handle.abort();
        }
    }
}

impl Drop for AiStream {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAvailability {
    pub available: bool,
    pub authenticated: bool,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiModelInfo {
    pub id: String,
    pub display_name: Option<String>,
    pub owned_by: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSafety {
    ReadOnly,
    RequiresConfirmation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    pub safety: ToolSafety,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub call_id: String,
    pub name: String,
    pub arguments: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResultMessage {
    pub call_id: String,
    pub tool_name: String,
    pub content: serde_json::Value,
    pub is_error: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum ChatTranscriptMessage {
    User {
        content: String,
    },
    Assistant {
        text: String,
        #[serde(default)]
        tool_calls: Vec<ToolCallRequest>,
    },
    ToolResult(ToolResultMessage),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProviderToolTurnRequest {
    pub capability: AiCapability,
    pub system_prompt: Option<String>,
    pub messages: Vec<ChatTranscriptMessage>,
    pub message_images: BTreeMap<usize, Vec<ChatImageAttachment>>,
    pub tools: Vec<ToolDefinition>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub timeout_ms: Option<u64>,
}

impl ProviderToolTurnRequest {
    pub fn images_for_message(&self, idx: usize) -> &[ChatImageAttachment] {
        self.message_images
            .get(&idx)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn has_images(&self) -> bool {
        self.message_images.values().any(|imgs| !imgs.is_empty())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderToolTurnResponse {
    pub text: String,
    pub tool_calls: Vec<ToolCallRequest>,
    pub model: String,
    pub usage: TokenUsage,
    pub finish_reason: Option<String>,
}

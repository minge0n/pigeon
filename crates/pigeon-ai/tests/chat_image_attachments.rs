mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::{MockHttpServer, MockResponse};
#[cfg(unix)]
use pigeon_ai::{AgyCliProvider, ClaudeAgentCliProvider};
use pigeon_ai::{
    AiCapability, AiChatSession, AiError, AiProvider, AiProviderConfig, AiRuntime, AiSettings,
    AnthropicProvider, ChatGptOAuthCredentials, ChatGptOAuthProvider, ChatImageAttachment,
    ChatTranscriptMessage, GeminiProvider, MAX_CHAT_IMAGE_BYTES, MAX_CHAT_IMAGES_PER_TURN,
    NoCredentials, OpenAiCompatibleProvider, PersistedChatSession, PigeonReadToolCall,
    PigeonToolExecutor, ProviderToolTurnRequest, SecretString, StaticCredentialStore,
    validate_chat_images,
};
use serde_json::json;
#[cfg(unix)]
use tempfile::TempDir;

const SAMPLE_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00,
];
const SAMPLE_JPEG: &[u8] = &[
    0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00,
];
const SAMPLE_GIF: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00";
const SAMPLE_WEBP: &[u8] = b"RIFF\x18\x00\x00\x00WEBPVP8 \x0c\x00\x00\x00";

struct NoopExecutor;

#[async_trait]
impl PigeonToolExecutor for NoopExecutor {
    async fn execute_read_tool(
        &self,
        _call: PigeonReadToolCall,
    ) -> Result<serde_json::Value, String> {
        Ok(json!({"ok": true}))
    }
}

#[test]
fn validates_supported_raster_magic_bytes_and_rejects_svg_oversized_and_excess_count() {
    let png = ChatImageAttachment::from_bytes(Some("shot.png".to_owned()), "image/png", SAMPLE_PNG)
        .expect("valid png");
    assert_eq!(png.media_type, "image/png");
    assert!(png.data_url().starts_with("data:image/png;base64,"));
    assert_eq!(png.validate().expect("validate png"), SAMPLE_PNG.len());

    let jpeg =
        ChatImageAttachment::from_bytes(Some("photo.jpg".to_owned()), "image/jpg", SAMPLE_JPEG)
            .expect("image/jpg alias normalizes to image/jpeg");
    assert_eq!(jpeg.media_type, "image/jpeg");

    let gif = ChatImageAttachment::from_bytes(None, "image/gif", SAMPLE_GIF).expect("valid gif");
    assert_eq!(gif.media_type, "image/gif");

    let webp =
        ChatImageAttachment::from_bytes(None, "image/webp", SAMPLE_WEBP).expect("valid webp");
    assert_eq!(webp.media_type, "image/webp");

    let svg_err = ChatImageAttachment::from_bytes(
        Some("icon.svg".to_owned()),
        "image/svg+xml",
        b"<svg xmlns='http://www.w3.org/2000/svg'></svg>",
    )
    .expect_err("SVG must be strictly rejected");
    assert!(matches!(svg_err, AiError::InvalidRequest(_)));

    let mismatch_err =
        ChatImageAttachment::from_bytes(Some("fake.png".to_owned()), "image/png", SAMPLE_JPEG)
            .expect_err("MIME/magic mismatch must be rejected");
    assert!(matches!(mismatch_err, AiError::InvalidRequest(_)));

    let mut huge_png = SAMPLE_PNG.to_vec();
    huge_png.resize(MAX_CHAT_IMAGE_BYTES + 1, 0);
    let size_err =
        ChatImageAttachment::from_bytes(Some("huge.png".to_owned()), "image/png", &huge_png)
            .expect_err(">10 MiB image must be rejected");
    assert!(matches!(size_err, AiError::InvalidRequest(_)));

    let four = vec![png.clone(), jpeg.clone(), gif.clone(), webp.clone()];
    validate_chat_images(&four).expect("4 images allowed");
    let mut five = four;
    five.push(png);
    let count_err = validate_chat_images(&five).expect_err(">4 images must be rejected");
    assert!(matches!(count_err, AiError::InvalidRequest(_)));
    assert_eq!(MAX_CHAT_IMAGES_PER_TURN, 4);
}

#[test]
fn persisted_chat_session_remains_backward_compatible_with_legacy_json_and_roundtrips_images() {
    let legacy_json = json!({
        "id": "sess-legacy",
        "title": "Old chat",
        "created_at_ms": 100,
        "updated_at_ms": 200,
        "messages": [
            { "role": "user", "content": "Hello" },
            { "role": "assistant", "text": "Hi!", "tool_calls": [] }
        ],
        "pending_actions": []
    })
    .to_string();
    let decoded: PersistedChatSession =
        serde_json::from_str(&legacy_json).expect("legacy session without message_images loads");
    assert!(decoded.message_images.is_empty());

    let encoded_without_images = serde_json::to_string(&decoded).expect("re-encode");
    assert!(
        !encoded_without_images.contains("message_images"),
        "empty message_images must be omitted from JSON"
    );

    let png =
        ChatImageAttachment::from_bytes(Some("receipt.png".to_owned()), "image/png", SAMPLE_PNG)
            .expect("png");
    let mut with_images = decoded;
    with_images.message_images.insert(0, vec![png.clone()]);
    let roundtrip: PersistedChatSession =
        serde_json::from_str(&serde_json::to_string(&with_images).expect("encode"))
            .expect("decode");
    assert_eq!(roundtrip.message_images.get(&0), Some(&vec![png]));
}

#[tokio::test]
async fn anthropic_provider_serializes_base64_image_blocks_in_tool_turn() {
    let server = MockHttpServer::start(vec![MockResponse::Json {
        status: 200,
        headers: vec![],
        body: json!({
            "model": "claude-sonnet-5-6",
            "stop_reason": "end_turn",
            "content": [{ "type": "text", "text": "Looks like a receipt." }]
        })
        .to_string(),
    }])
    .await;

    let provider = AnthropicProvider::new(
        server.base_url.clone(),
        "claude-sonnet-5-6",
        SecretString::new("sk-ant-test"),
    )
    .expect("anthropic");
    let img =
        ChatImageAttachment::from_bytes(Some("receipt.png".to_owned()), "image/png", SAMPLE_PNG)
            .expect("png");
    let mut images = BTreeMap::new();
    images.insert(0, vec![img.clone()]);

    provider
        .complete_tool_turn(&ProviderToolTurnRequest {
            capability: AiCapability::SidebarChat,
            system_prompt: None,
            messages: vec![ChatTranscriptMessage::User {
                content: "What is in this image?".to_owned(),
            }],
            message_images: images,
            tools: vec![],
            max_tokens: None,
            temperature: None,
            timeout_ms: None,
        })
        .await
        .expect("anthropic tool turn");

    let req: serde_json::Value = serde_json::from_str(&server.requests()[0].body).expect("json");
    let blocks = req["messages"][0]["content"]
        .as_array()
        .expect("content blocks array");
    assert!(blocks.iter().any(|b| {
        b["type"] == "image"
            && b["source"]["type"] == "base64"
            && b["source"]["media_type"] == "image/png"
            && b["source"]["data"] == img.data_base64
    }));
    assert!(
        blocks
            .iter()
            .any(|b| b["type"] == "text" && b["text"] == "What is in this image?")
    );
}

#[tokio::test]
async fn openai_compatible_provider_uses_string_without_images_and_image_url_array_with_images() {
    let ok_resp = || {
        MockResponse::Json {
        status: 200,
        headers: vec![],
        body: json!({
            "model": "gpt-4.1-mini",
            "choices": [{ "message": { "role": "assistant", "content": "Done." }, "finish_reason": "stop" }]
        })
        .to_string(),
    }
    };
    let server = MockHttpServer::start(vec![ok_resp(), ok_resp()]).await;
    let provider =
        OpenAiCompatibleProvider::new(format!("{}/v1", server.base_url), "gpt-4.1-mini", None)
            .expect("openai");

    provider
        .complete_tool_turn(&ProviderToolTurnRequest {
            capability: AiCapability::SidebarChat,
            system_prompt: None,
            messages: vec![ChatTranscriptMessage::User {
                content: "Plain text only".to_owned(),
            }],
            message_images: BTreeMap::new(),
            tools: vec![],
            max_tokens: None,
            temperature: None,
            timeout_ms: None,
        })
        .await
        .expect("text turn");

    let img =
        ChatImageAttachment::from_bytes(Some("shot.jpg".to_owned()), "image/jpeg", SAMPLE_JPEG)
            .expect("jpeg");
    let mut images = BTreeMap::new();
    images.insert(0, vec![img.clone()]);
    provider
        .complete_tool_turn(&ProviderToolTurnRequest {
            capability: AiCapability::SidebarChat,
            system_prompt: None,
            messages: vec![ChatTranscriptMessage::User {
                content: "Describe this photo".to_owned(),
            }],
            message_images: images,
            tools: vec![],
            max_tokens: None,
            temperature: None,
            timeout_ms: None,
        })
        .await
        .expect("image turn");

    let reqs = server.requests();
    let plain_body: serde_json::Value = serde_json::from_str(&reqs[0].body).expect("plain json");
    assert_eq!(
        plain_body["messages"][0]["content"],
        json!("Plain text only")
    );

    let img_body: serde_json::Value = serde_json::from_str(&reqs[1].body).expect("img json");
    let content = img_body["messages"][0]["content"]
        .as_array()
        .expect("multimodal content array");
    assert_eq!(content[0]["type"], json!("text"));
    assert_eq!(content[0]["text"], json!("Describe this photo"));
    assert_eq!(content[1]["type"], json!("image_url"));
    assert_eq!(content[1]["image_url"]["url"], json!(img.data_url()));
}

#[tokio::test]
async fn chatgpt_oauth_siwc_provider_emits_input_image_and_input_text_blocks() {
    let server = MockHttpServer::start(vec![MockResponse::Sse {
        status: 200,
        chunks: vec![
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_img\",\"model\":\"gpt-5\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Saw the WebP.\"}]}]}}\n\n".to_owned(),
        ],
        delay_per_chunk: Duration::ZERO,
    }])
    .await;

    let provider = ChatGptOAuthProvider::new(
        server.base_url.clone(),
        format!("{}/v1", server.base_url),
        "gpt-5",
        ChatGptOAuthCredentials {
            access_token: SecretString::new("tok_siwc_img"),
            refresh_token: None,
            client_id: "oaiapp_img_test".to_owned(),
            expires_at: None,
            account_email: None,
        },
    )
    .expect("siwc");
    let img =
        ChatImageAttachment::from_bytes(Some("chart.webp".to_owned()), "image/webp", SAMPLE_WEBP)
            .expect("webp");
    let mut images = BTreeMap::new();
    images.insert(0, vec![img.clone()]);

    let resp = provider
        .complete_tool_turn(&ProviderToolTurnRequest {
            capability: AiCapability::SidebarChat,
            system_prompt: None,
            messages: vec![ChatTranscriptMessage::User {
                content: "Explain chart".to_owned(),
            }],
            message_images: images,
            tools: vec![],
            max_tokens: None,
            temperature: None,
            timeout_ms: Some(10_000),
        })
        .await
        .expect("siwc image turn");
    assert_eq!(resp.text, "Saw the WebP.");

    let body: serde_json::Value = serde_json::from_str(&server.requests()[0].body).expect("json");
    let content = body["input"][0]["content"]
        .as_array()
        .expect("siwc content array");
    assert_eq!(content[0]["type"], json!("input_text"));
    assert_eq!(content[0]["text"], json!("Explain chart"));
    assert_eq!(content[1]["type"], json!("input_image"));
    assert_eq!(content[1]["image_url"], json!(img.data_url()));
}

#[tokio::test]
async fn gemini_provider_emits_inline_data_parts_alongside_text() {
    let server = MockHttpServer::start(vec![MockResponse::Json {
        status: 200,
        headers: vec![],
        body: json!({
            "candidates": [{
                "content": { "role": "model", "parts": [{ "text": "Got the GIF." }] },
                "finishReason": "STOP"
            }]
        })
        .to_string(),
    }])
    .await;

    let provider = GeminiProvider::new(
        format!("{}/v1beta", server.base_url),
        "gemini-2.5-flash",
        SecretString::new("AIza-img-test"),
    )
    .expect("gemini");
    let img = ChatImageAttachment::from_bytes(Some("anim.gif".to_owned()), "image/gif", SAMPLE_GIF)
        .expect("gif");
    let mut images = BTreeMap::new();
    images.insert(0, vec![img.clone()]);

    let resp = provider
        .complete_tool_turn(&ProviderToolTurnRequest {
            capability: AiCapability::SidebarChat,
            system_prompt: None,
            messages: vec![ChatTranscriptMessage::User {
                content: "Check gif".to_owned(),
            }],
            message_images: images,
            tools: vec![],
            max_tokens: None,
            temperature: None,
            timeout_ms: None,
        })
        .await
        .expect("gemini image turn");
    assert_eq!(resp.text, "Got the GIF.");

    let body: serde_json::Value = serde_json::from_str(&server.requests()[0].body).expect("json");
    let parts = body["contents"][0]["parts"]
        .as_array()
        .expect("parts array");
    assert_eq!(parts[0]["text"], json!("Check gif"));
    assert_eq!(parts[1]["inlineData"]["mimeType"], json!("image/gif"));
    assert_eq!(parts[1]["inlineData"]["data"], json!(img.data_base64));
}

#[cfg(unix)]
#[tokio::test]
async fn claude_cli_uses_stream_json_for_images_and_agy_cli_returns_clear_error() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().expect("tempdir");
    let args_log = dir.path().join("args.txt");
    let stdin_log = dir.path().join("stdin.txt");
    let script_path = dir.path().join("mock-claude");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\ncat > \"{}\"\nprintf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"structured_output\":{{\"step_type\":\"respond\",\"assistant_text\":\"Image read via stream-json\",\"tool_calls\":[]}}}}'\n",
        args_log.display(),
        stdin_log.display(),
    );
    std::fs::write(&script_path, script).expect("write mock claude");
    let mut perms = std::fs::metadata(&script_path).expect("meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script_path, perms).expect("chmod");

    let claude = ClaudeAgentCliProvider::new(Some(script_path), Some("sonnet".to_owned()), 15);
    let img =
        ChatImageAttachment::from_bytes(Some("slide.png".to_owned()), "image/png", SAMPLE_PNG)
            .expect("png");
    let mut images = BTreeMap::new();
    images.insert(0, vec![img.clone()]);

    let turn_req = ProviderToolTurnRequest {
        capability: AiCapability::SidebarChat,
        system_prompt: Some("Assist".to_owned()),
        messages: vec![ChatTranscriptMessage::User {
            content: "Summarize screenshot".to_owned(),
        }],
        message_images: images,
        tools: vec![],
        max_tokens: None,
        temperature: None,
        timeout_ms: Some(10_000),
    };

    let resp = claude
        .complete_tool_turn(&turn_req)
        .await
        .expect("claude cli image turn");
    assert_eq!(resp.text, "Image read via stream-json");

    let args_text = std::fs::read_to_string(&args_log).expect("read args");
    assert!(args_text.contains("--input-format\nstream-json"));
    assert!(args_text.contains("--output-format\nstream-json"));

    let stdin_line = std::fs::read_to_string(&stdin_log).expect("read stdin");
    let payload: serde_json::Value =
        serde_json::from_str(stdin_line.trim()).expect("valid NDJSON stream-json line");
    assert_eq!(payload["type"], json!("user"));
    let blocks = payload["message"]["content"]
        .as_array()
        .expect("stream-json content blocks");
    assert!(blocks.iter().any(|b| {
        b["type"] == "image"
            && b["source"]["type"] == "base64"
            && b["source"]["media_type"] == "image/png"
            && b["source"]["data"] == img.data_base64
    }));

    let agy = AgyCliProvider::new(None, Some("gemini-4-neon".to_owned()), None, 15);
    let agy_err = agy
        .complete_tool_turn(&turn_req)
        .await
        .expect_err("agy cli must reject image attachments with a clear error");
    assert!(matches!(agy_err, AiError::InvalidRequest(ref msg) if msg.contains("image")));
}

#[tokio::test]
async fn runtime_chat_turn_with_images_persists_attachments_and_respects_kill_switch() {
    let server = MockHttpServer::start(vec![MockResponse::Json {
        status: 200,
        headers: vec![],
        body: json!({
            "model": "gpt-4.1-mini",
            "choices": [{ "message": { "role": "assistant", "content": "Analyzed image." }, "finish_reason": "stop" }]
        })
        .to_string(),
    }])
    .await;

    let img =
        ChatImageAttachment::from_bytes(Some("invoice.png".to_owned()), "image/png", SAMPLE_PNG)
            .expect("png");

    let disabled_runtime = AiRuntime::new(AiSettings::default(), Arc::new(NoCredentials));
    let mut disabled_session = AiChatSession::new();
    assert!(matches!(
        disabled_runtime
            .run_chat_turn_with_images(
                &mut disabled_session,
                "check this",
                vec![img.clone()],
                Arc::new(NoopExecutor),
                None,
            )
            .await,
        Err(AiError::Disabled)
    ));
    assert!(server.requests().is_empty());

    let enabled_runtime = AiRuntime::new(
        AiSettings {
            enabled: true,
            sidebar_chat: true,
            provider: AiProviderConfig::OpenAiCompatible {
                base_url: format!("{}/v1", server.base_url),
                model: "gpt-4.1-mini".to_owned(),
                credential_key: None,
                requires_api_key: false,
            },
            ..Default::default()
        },
        Arc::new(StaticCredentialStore::new()),
    );
    let mut session = AiChatSession::new();
    let outcome = enabled_runtime
        .run_chat_turn_with_images(
            &mut session,
            "",
            vec![img.clone()],
            Arc::new(NoopExecutor),
            None,
        )
        .await
        .expect("image-only turn succeeds");
    assert_eq!(outcome.assistant_text, "Analyzed image.");
    assert_eq!(session.message_images(0), &[img]);
}

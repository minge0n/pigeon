mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::{MockHttpServer, MockResponse};
#[cfg(unix)]
use pigeon_ai::{AgyCliProvider, AgyEffort, ClaudeAgentCliProvider};
use pigeon_ai::{
    AiCapability, AiChatSession, AiError, AiProvider, AiProviderConfig, AiProviderKind, AiRequest,
    AiResponse, AiRuntime, AiSettings, AiStream, AnthropicProvider, ChatGptOAuthCredentials,
    ChatGptOAuthProvider, ChatImageAttachment, ChatTranscriptMessage, GeminiProvider,
    MAX_CHAT_IMAGE_BYTES, MAX_CHAT_IMAGES_PER_TURN, MAX_PROVIDER_IMAGE_BASE64_BYTES, NoCredentials,
    OpenAiCompatibleProvider, PersistedChatSession, PigeonReadToolCall, PigeonToolExecutor,
    ProviderAvailability, ProviderFactory, ProviderToolTurnRequest, ProviderToolTurnResponse,
    SecretString, StaticCredentialStore, TokenUsage, validate_chat_images,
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
const SAMPLE_GIF: &[u8] = &[
    b'G', b'I', b'F', b'8', b'9', b'a', 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0xFF, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44,
    0x01, 0x00, 0x3B,
];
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
    assert_eq!(parts[1]["inlineData"]["mimeType"], json!("image/png"));
    let png_b64 = parts[1]["inlineData"]["data"]
        .as_str()
        .expect("transcoded png base64");
    assert!(!png_b64.is_empty());
    assert!(png_b64.starts_with("iVBORw0KGgo"));
}

#[cfg(unix)]
#[tokio::test]
async fn claude_cli_interleaves_images_per_turn_and_agy_cli_uses_acp_multimodal() {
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
    let img1 =
        ChatImageAttachment::from_bytes(Some("slide1.png".to_owned()), "image/png", SAMPLE_PNG)
            .expect("png 1");
    let img2 =
        ChatImageAttachment::from_bytes(Some("slide2.png".to_owned()), "image/png", SAMPLE_PNG)
            .expect("png 2");
    let mut images = BTreeMap::new();
    images.insert(0, vec![img1.clone()]);
    images.insert(2, vec![img2.clone()]);

    let turn_req = ProviderToolTurnRequest {
        capability: AiCapability::SidebarChat,
        system_prompt: Some("Assist".to_owned()),
        messages: vec![
            ChatTranscriptMessage::User {
                content: "FIRST question".to_owned(),
            },
            ChatTranscriptMessage::Assistant {
                text: "First answer".to_owned(),
                tool_calls: vec![],
            },
            ChatTranscriptMessage::User {
                content: "SECOND question".to_owned(),
            },
        ],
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
    let kinds: Vec<&str> = blocks
        .iter()
        .map(|b| b["type"].as_str().expect("block type"))
        .collect();
    assert_eq!(
        kinds,
        vec!["text", "text", "image", "text", "text", "image"]
    );
    assert!(
        blocks[1]["text"]
            .as_str()
            .unwrap()
            .contains("FIRST question")
    );
    assert_eq!(blocks[2]["source"]["data"], json!(img1.data_base64));
    assert!(
        blocks[4]["text"]
            .as_str()
            .unwrap()
            .contains("SECOND question")
    );
    assert_eq!(blocks[5]["source"]["data"], json!(img2.data_base64));

    let acp_args_log = dir.path().join("agy-acp-args.txt");
    let acp_req_log = dir.path().join("agy-acp-reqs.ndjson");
    let agy_script = dir.path().join("mock-agy");
    let agy_body = format!(
        r#"#!/bin/sh
printf '%s\n' "$@" > "{args}"
if [ "${{1:-}}" = "acp" ]; then
    while IFS= read -r line; do
        printf '%s\n' "$line" >> "{reqs}"
        case "$line" in
            *'"method":"initialize"'*)
                printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1,"agentCapabilities":{{"promptCapabilities":{{"image":true}}}}}}}}'
                ;;
            *'"method":"session/new"'*)
                printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"sessionId":"sess-42","models":{{"currentModelId":"gemini-4-neon-high","availableModels":[{{"modelId":"gemini-4-neon-medium"}},{{"modelId":"gemini-4-neon-high"}}]}}}}}}'
                ;;
            *'"method":"session/set_model"'*)
                printf '%s\n' '{{"jsonrpc":"2.0","id":3,"result":{{}}}}'
                ;;
            *'"method":"session/prompt"'*)
                printf '%s\n' '{{"jsonrpc":"2.0","id":99,"method":"session/request_permission","params":{{"tool":"command"}}}}'
                IFS= read -r perm_reply
                printf '%s\n' "$perm_reply" >> "{reqs}"
                printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"sess-42","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"{{\"step_type\":\"respond\","}}}}}}}}'
                printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"sess-42","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"\"assistant_text\":\"Saw both images via ACP\",\"tool_calls\":[]}}"}}}}}}}}'
                printf '%s\n' '{{"jsonrpc":"2.0","id":4,"result":{{"stopReason":"end_turn","usage":{{"inputTokens":120,"outputTokens":18}}}}}}'
                ;;
        esac
    done
    exit 0
fi
cat >/dev/null
printf '%s\n' '{{"type":"result","is_error":false,"structured_output":{{"step_type":"respond","assistant_text":"Text turn OK","tool_calls":[]}}}}'
"#,
        args = acp_args_log.display(),
        reqs = acp_req_log.display(),
    );
    std::fs::write(&agy_script, agy_body).expect("write mock agy");
    let mut agy_perms = std::fs::metadata(&agy_script).expect("meta").permissions();
    agy_perms.set_mode(0o755);
    std::fs::set_permissions(&agy_script, agy_perms).expect("chmod");

    let gif_img =
        ChatImageAttachment::from_bytes(Some("anim.gif".to_owned()), "image/gif", SAMPLE_GIF)
            .expect("gif");
    let mut agy_images = BTreeMap::new();
    agy_images.insert(0, vec![img1.clone(), gif_img]);
    let agy_req = ProviderToolTurnRequest {
        capability: AiCapability::SidebarChat,
        system_prompt: Some("Assist".to_owned()),
        messages: vec![ChatTranscriptMessage::User {
            content: "Describe both images".to_owned(),
        }],
        message_images: agy_images,
        tools: vec![],
        max_tokens: None,
        temperature: None,
        timeout_ms: Some(10_000),
    };

    let agy = AgyCliProvider::new(
        Some(agy_script.clone()),
        Some("gemini-4-neon".to_owned()),
        Some(AgyEffort::Medium),
        15,
    );
    let agy_resp = agy
        .complete_tool_turn(&agy_req)
        .await
        .expect("agy acp multimodal turn succeeds");
    assert_eq!(agy_resp.text, "Saw both images via ACP");
    assert_eq!(agy_resp.usage.input_tokens, Some(120));
    assert_eq!(agy_resp.usage.output_tokens, Some(18));

    let acp_args = std::fs::read_to_string(&acp_args_log).expect("read agy acp args");
    assert!(acp_args.contains("acp"));
    assert!(acp_args.contains("--sandbox"));
    assert!(acp_args.contains("--include-default-customizations=false"));

    let acp_reqs = std::fs::read_to_string(&acp_req_log).expect("read agy acp reqs");
    let parsed_lines: Vec<serde_json::Value> = acp_reqs
        .lines()
        .map(|line| serde_json::from_str(line).expect("jsonrpc line"))
        .collect();
    assert!(parsed_lines.iter().any(|v| {
        v["method"] == "session/set_model" && v["params"]["modelId"] == "gemini-4-neon-medium"
    }));
    assert!(
        parsed_lines
            .iter()
            .any(|v| { v["id"] == 99 && v["result"]["outcome"]["outcome"] == "cancelled" })
    );
    let prompt_req = parsed_lines
        .iter()
        .find(|v| v["method"] == "session/prompt")
        .expect("session/prompt sent");
    let acp_prompt_blocks = prompt_req["params"]["prompt"]
        .as_array()
        .expect("prompt blocks");
    let acp_images: Vec<&serde_json::Value> = acp_prompt_blocks
        .iter()
        .filter(|b| b["type"] == "image")
        .collect();
    assert_eq!(acp_images.len(), 2);
    assert_eq!(acp_images[0]["mimeType"], json!("image/png"));
    assert_eq!(acp_images[0]["data"], json!(img1.data_base64));
    assert_eq!(
        acp_images[1]["mimeType"],
        json!("image/png"),
        "GIF must be transcoded to PNG for agy acp"
    );

    let mut session = AiChatSession::new();
    let runtime = AiRuntime::new(
        AiSettings {
            enabled: true,
            sidebar_chat: true,
            provider: AiProviderConfig::AgyCli {
                binary_path: Some(agy_script),
                model: Some("gemini-4-neon".to_owned()),
                effort: Some(AgyEffort::Medium),
                timeout_secs: 15,
            },
            ..Default::default()
        },
        Arc::new(NoCredentials),
    );
    let outcome = runtime
        .run_chat_turn_with_images(
            &mut session,
            "Look at this",
            vec![img1],
            Arc::new(NoopExecutor),
            None,
        )
        .await
        .expect("runtime agy image turn succeeds");
    assert_eq!(outcome.assistant_text, "Saw both images via ACP");
    let follow_up = runtime
        .run_chat_turn(&mut session, "Follow-up text", Arc::new(NoopExecutor), None)
        .await
        .expect("follow-up turn after image succeeds on agy");
    assert_eq!(follow_up.assistant_text, "Saw both images via ACP");
}

#[tokio::test]
async fn oversized_image_is_downscaled_within_provider_base64_limit() {
    let mut img = image::RgbaImage::new(1_800, 1_200);
    for (x, y, pixel) in img.enumerate_pixels_mut() {
        let r = ((x.wrapping_mul(37) ^ y.wrapping_mul(17)) & 0xFF) as u8;
        let g = ((x.wrapping_mul(13).wrapping_add(y.wrapping_mul(53))) & 0xFF) as u8;
        let b = ((x ^ y.wrapping_mul(29)) & 0xFF) as u8;
        *pixel = image::Rgba([r, g, b, 255]);
    }
    let mut png_bytes = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .expect("encode noisy png");
    let attachment =
        ChatImageAttachment::from_bytes(Some("retina.png".to_owned()), "image/png", &png_bytes)
            .expect("valid large png");
    assert!(
        attachment.data_base64.len() > MAX_PROVIDER_IMAGE_BASE64_BYTES,
        "fixture must exceed 4.5 MB base64 cap (got {})",
        attachment.data_base64.len()
    );

    let server = MockHttpServer::start(vec![MockResponse::Json {
        status: 200,
        headers: vec![],
        body: json!({
            "model": "claude-sonnet-5-6",
            "stop_reason": "end_turn",
            "content": [{ "type": "text", "text": "Compressed cleanly." }]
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
    let mut images = BTreeMap::new();
    images.insert(0, vec![attachment]);

    let resp = provider
        .complete_tool_turn(&ProviderToolTurnRequest {
            capability: AiCapability::SidebarChat,
            system_prompt: None,
            messages: vec![ChatTranscriptMessage::User {
                content: "Read screenshot".to_owned(),
            }],
            message_images: images,
            tools: vec![],
            max_tokens: None,
            temperature: None,
            timeout_ms: None,
        })
        .await
        .expect("anthropic handles normalized image");
    assert_eq!(resp.text, "Compressed cleanly.");

    let sent: serde_json::Value = serde_json::from_str(&server.requests()[0].body).expect("json");
    let data = sent["messages"][0]["content"][0]["source"]["data"]
        .as_str()
        .expect("base64 data");
    assert!(
        data.len() <= MAX_PROVIDER_IMAGE_BASE64_BYTES,
        "sent base64 {} exceeded provider cap {}",
        data.len(),
        MAX_PROVIDER_IMAGE_BASE64_BYTES
    );
}

#[tokio::test]
async fn history_pruning_enforces_real_image_byte_budget_and_non_image_provider_strips_history() {
    let ok_resp = || {
        MockResponse::Json {
        status: 200,
        headers: vec![],
        body: json!({
            "model": "gpt-4.1-mini",
            "choices": [{ "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }]
        })
        .to_string(),
    }
    };
    let server = MockHttpServer::start(vec![ok_resp(), ok_resp(), ok_resp(), ok_resp()]).await;
    let runtime = AiRuntime::new(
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
        Arc::new(NoCredentials),
    );
    let make_3mb_png = |tag: u8| {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.resize(3 * 1024 * 1024, tag);
        ChatImageAttachment::from_bytes(Some(format!("{tag}.png")), "image/png", &bytes)
            .expect("3mb png")
    };

    let mut session = AiChatSession::new();
    for turn in 0..3u8 {
        let imgs = vec![make_3mb_png(turn * 2), make_3mb_png(turn * 2 + 1)];
        runtime
            .run_chat_turn_with_images(
                &mut session,
                format!("Turn {turn}"),
                imgs,
                Arc::new(NoopExecutor),
                None,
            )
            .await
            .expect("image turn");
    }
    runtime
        .run_chat_turn(&mut session, "text only", Arc::new(NoopExecutor), None)
        .await
        .expect("text follow-up");

    let reqs = server.requests();
    assert!(
        reqs[3].body.len() < 20_000_000,
        "text-only request size was {} bytes",
        reqs[3].body.len()
    );
    assert!(reqs[3].body.contains("[earlier image attachment omitted]"));

    for kind in [
        AiProviderKind::Anthropic,
        AiProviderKind::OpenAiCompatible,
        AiProviderKind::Gemini,
        AiProviderKind::ChatGptOAuth,
        AiProviderKind::ClaudeAgentCli,
        AiProviderKind::AgyCli,
    ] {
        assert!(kind.supports_images());
    }

    struct TextOnlyProvider;
    #[async_trait]
    impl AiProvider for TextOnlyProvider {
        fn kind(&self) -> AiProviderKind {
            AiProviderKind::OpenAiCompatible
        }
        fn supports_images(&self) -> bool {
            false
        }
        async fn complete(&self, _req: &AiRequest) -> Result<AiResponse, AiError> {
            unreachable!()
        }
        async fn stream(&self, _req: &AiRequest) -> Result<AiStream, AiError> {
            unreachable!()
        }
        async fn probe(&self) -> Result<ProviderAvailability, AiError> {
            unreachable!()
        }
        async fn complete_tool_turn(
            &self,
            request: &ProviderToolTurnRequest,
        ) -> Result<ProviderToolTurnResponse, AiError> {
            assert!(!request.has_images(), "historical images must be stripped");
            let first_user = match &request.messages[0] {
                ChatTranscriptMessage::User { content } => content.as_str(),
                _ => "",
            };
            assert!(first_user.contains("[image omitted]"));
            Ok(ProviderToolTurnResponse {
                text: "text-only ok".to_owned(),
                tool_calls: vec![],
                model: "text-only".to_owned(),
                usage: TokenUsage::default(),
                finish_reason: Some("stop".to_owned()),
            })
        }
    }
    struct TextOnlyFactory;
    impl ProviderFactory for TextOnlyFactory {
        fn build(
            &self,
            _config: &AiProviderConfig,
            _api_key: Option<SecretString>,
        ) -> Result<Arc<dyn AiProvider>, AiError> {
            Ok(Arc::new(TextOnlyProvider))
        }
    }

    let text_only_runtime = AiRuntime::with_factory(
        AiSettings {
            enabled: true,
            sidebar_chat: true,
            provider: AiProviderConfig::ollama("text-only"),
            ..Default::default()
        },
        Arc::new(NoCredentials),
        Arc::new(TextOnlyFactory),
    );
    let img_err = text_only_runtime
        .run_chat_turn_with_images(
            &mut session,
            "with image",
            vec![ChatImageAttachment::from_bytes(None, "image/png", SAMPLE_PNG).unwrap()],
            Arc::new(NoopExecutor),
            None,
        )
        .await
        .expect_err("current turn image must be rejected on non-image provider");
    assert!(matches!(img_err, AiError::InvalidRequest(_)));

    let ok = text_only_runtime
        .run_chat_turn(&mut session, "follow-up text", Arc::new(NoopExecutor), None)
        .await
        .expect("text-only follow-up succeeds after stripping historical images");
    assert_eq!(ok.assistant_text, "text-only ok");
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

#[tokio::test]
async fn prepares_24mp_jpeg_tall_png_and_exif_rotated_portrait_jpeg() {
    use base64::Engine as _;
    use image::ImageEncoder;
    use image::codecs::jpeg::JpegEncoder;
    use image::codecs::png::PngEncoder;

    let make_rgb = |w: u32, h: u32, amp: u8| -> Vec<u8> {
        let mut s = 88_172_645_463_325_252u64;
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 3];
        for (i, b) in buf.iter_mut().enumerate() {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            *b = (((i / 3 / 64) % 180) as u8).wrapping_add((s as u8) % amp.max(1));
        }
        buf
    };

    let mut jpeg_24mp = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg_24mp, 70)
        .write_image(
            &make_rgb(5_712, 4_284, 40),
            5_712,
            4_284,
            image::ExtendedColorType::Rgb8,
        )
        .expect("encode 24MP jpeg");
    let att_24mp = ChatImageAttachment::from_bytes(
        Some("iphone_24mp.jpg".to_owned()),
        "image/jpeg",
        &jpeg_24mp,
    )
    .expect("24MP attachment");

    let mut tall_png = Vec::new();
    let tall_rgba = vec![240u8; 1_200 * 9_000 * 4];
    PngEncoder::new(&mut tall_png)
        .write_image(&tall_rgba, 1_200, 9_000, image::ExtendedColorType::Rgba8)
        .expect("encode tall png");
    let att_tall =
        ChatImageAttachment::from_bytes(Some("tall.png".to_owned()), "image/png", &tall_png)
            .expect("tall png attachment");
    assert!(
        att_tall.data_base64.len() < MAX_PROVIDER_IMAGE_BASE64_BYTES,
        "tall PNG fixture must be below byte cap so dimension trigger is exercised"
    );

    let mut rotated_jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut rotated_jpeg, 80)
        .write_image(
            &make_rgb(600, 400, 40),
            600,
            400,
            image::ExtendedColorType::Rgb8,
        )
        .expect("encode landscape jpeg");
    let exif_payload: &[u8] =
        b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
    let mut app1 = vec![0xFF, 0xE1];
    app1.extend_from_slice(&((exif_payload.len() + 2) as u16).to_be_bytes());
    app1.extend_from_slice(exif_payload);
    rotated_jpeg.splice(2..2, app1);
    let att_exif = ChatImageAttachment::from_bytes(
        Some("portrait_exif6.jpg".to_owned()),
        "image/jpeg",
        &rotated_jpeg,
    )
    .expect("exif jpeg attachment");

    let ok_resp = || MockResponse::Json {
        status: 200,
        headers: vec![],
        body: json!({
            "model": "claude-sonnet-5-6",
            "stop_reason": "end_turn",
            "content": [{ "type": "text", "text": "ok" }]
        })
        .to_string(),
    };
    let server = MockHttpServer::start(vec![ok_resp(), ok_resp(), ok_resp()]).await;
    let provider = AnthropicProvider::new(
        server.base_url.clone(),
        "claude-sonnet-5-6",
        SecretString::new("sk-ant-test"),
    )
    .expect("anthropic");

    for att in [att_24mp, att_tall, att_exif] {
        let mut images = BTreeMap::new();
        images.insert(0, vec![att]);
        provider
            .complete_tool_turn(&ProviderToolTurnRequest {
                capability: AiCapability::SidebarChat,
                system_prompt: None,
                messages: vec![ChatTranscriptMessage::User {
                    content: "inspect".to_owned(),
                }],
                message_images: images,
                tools: vec![],
                max_tokens: None,
                temperature: None,
                timeout_ms: None,
            })
            .await
            .expect("image turn succeeds");
    }

    let reqs = server.requests();
    let decode_sent = |idx: usize| -> (usize, u32, u32) {
        let body: serde_json::Value = serde_json::from_str(&reqs[idx].body).expect("json");
        let b64 = body["messages"][0]["content"][0]["source"]["data"]
            .as_str()
            .expect("base64 data");
        let raw = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .expect("decode base64");
        let img = image::load_from_memory(&raw).expect("decode sent image");
        (b64.len(), img.width(), img.height())
    };

    let (b64_24mp, w_24mp, h_24mp) = decode_sent(0);
    assert!(b64_24mp <= MAX_PROVIDER_IMAGE_BASE64_BYTES);
    assert!(w_24mp <= 2_048 && h_24mp <= 2_048);

    let (b64_tall, w_tall, h_tall) = decode_sent(1);
    assert!(b64_tall <= MAX_PROVIDER_IMAGE_BASE64_BYTES);
    assert!(
        w_tall <= 2_048 && h_tall <= 2_048,
        "tall 1200x9000 PNG must be downscaled below 8000px (got {w_tall}x{h_tall})"
    );

    let (_b64_exif, w_exif, h_exif) = decode_sent(2);
    assert_eq!(
        (w_exif, h_exif),
        (400, 600),
        "EXIF orientation 6 (Rotate90) must be applied so 600x400 arrives upright as 400x600"
    );
}

#[tokio::test]
async fn rejects_decompression_bomb_and_over_16384px_png_before_decoding_or_sending() {
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn png_chunk(chunk_type: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + data.len());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(chunk_type);
        out.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(chunk_type);
        crc_input.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
        out
    }

    fn synthetic_png(width: u32, height: u32, pad_bytes: usize) -> Vec<u8> {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        if pad_bytes > 0 {
            let mut text_data = b"pad\0".to_vec();
            text_data.resize(4 + pad_bytes, b'x');
            png.extend_from_slice(&png_chunk(b"tEXt", &text_data));
        }
        png.extend_from_slice(&png_chunk(
            b"IDAT",
            &[
                0x78, 0x01, 0x01, 0x00, 0x00, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x01,
            ],
        ));
        png.extend_from_slice(&png_chunk(b"IEND", &[]));
        png
    }

    let small_bomb_png = synthetic_png(12_000, 12_000, 0);
    let small_bomb = ChatImageAttachment::from_bytes(
        Some("small_bomb.png".to_owned()),
        "image/png",
        &small_bomb_png,
    )
    .expect("small bomb png attachment");
    assert!(small_bomb.data_base64.len() < MAX_PROVIDER_IMAGE_BASE64_BYTES);

    let large_bomb_png = synthetic_png(12_000, 12_000, 3_500_000);
    let large_bomb = ChatImageAttachment::from_bytes(
        Some("large_bomb.png".to_owned()),
        "image/png",
        &large_bomb_png,
    )
    .expect("large bomb png attachment");
    assert!(large_bomb.data_base64.len() > MAX_PROVIDER_IMAGE_BASE64_BYTES);

    let over_dim_png = synthetic_png(1_200, 20_000, 0);
    let over_dim = ChatImageAttachment::from_bytes(
        Some("tall_20k.png".to_owned()),
        "image/png",
        &over_dim_png,
    )
    .expect("over-dimension png attachment");
    assert!(over_dim.data_base64.len() < MAX_PROVIDER_IMAGE_BASE64_BYTES);

    let server = MockHttpServer::start(vec![]).await;
    let provider = AnthropicProvider::new(
        server.base_url.clone(),
        "claude-sonnet-5-6",
        SecretString::new("sk-ant-test"),
    )
    .expect("anthropic");

    for (label, att, expect_mem_msg) in [
        ("small_bomb", small_bomb, true),
        ("large_bomb", large_bomb, true),
        ("over_dim_20k", over_dim, false),
    ] {
        let mut images = BTreeMap::new();
        images.insert(0, vec![att]);
        let err = provider
            .complete_tool_turn(&ProviderToolTurnRequest {
                capability: AiCapability::SidebarChat,
                system_prompt: None,
                messages: vec![ChatTranscriptMessage::User {
                    content: "inspect".to_owned(),
                }],
                message_images: images,
                tools: vec![],
                max_tokens: None,
                temperature: None,
                timeout_ms: None,
            })
            .await
            .expect_err(&format!("{label} must be rejected"));
        match err {
            AiError::InvalidRequest(msg) => {
                if expect_mem_msg {
                    assert!(
                        msg.contains("256 MiB"),
                        "{label}: expected 256 MiB error, got: {msg}"
                    );
                }
            }
            other => panic!("{label}: expected InvalidRequest, got {other:?}"),
        }
    }

    assert!(
        server.requests().is_empty(),
        "rejected images must never be forwarded to the provider"
    );
}

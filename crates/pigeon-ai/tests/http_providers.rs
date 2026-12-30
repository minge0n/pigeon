mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{MockHttpServer, MockResponse};
use pigeon_ai::{
    AiCapability, AiError, AiMessage, AiProvider, AiProviderConfig, AiProviderKind, AiRequest,
    AiRuntime, AiSettings, AiStreamEvent, AnthropicProvider, GeminiProvider, JsonSchemaSpec,
    NoCredentials, OpenAiCompatibleProvider, SecretString, StaticCredentialStore,
};
use serde::Deserialize;

#[tokio::test]
async fn anthropic_complete_structured_stream_and_errors() {
    let secret = "sk-ant-test-secret-xyz";
    let server = MockHttpServer::start(vec![
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: serde_json::json!({
                "id": "msg_1",
                "model": "claude-sonnet-4-5",
                "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "Hello from Claude"}],
                "usage": {"input_tokens": 12, "output_tokens": 5}
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: serde_json::json!({
                "id": "msg_2",
                "model": "claude-sonnet-5-6",
                "stop_reason": "end_turn",
                "content": [{
                    "type": "text",
                    "text": "{\"title\":\"Design Review\"}"
                }],
                "usage": {"input_tokens": 20, "output_tokens": 10}
            })
            .to_string(),
        },
        MockResponse::Sse {
            status: 200,
            delay_per_chunk: Duration::from_millis(2),
            chunks: vec![
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":11}}}\n\n".to_owned(),
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n".to_owned(),
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"lo!\"}}\n\n".to_owned(),
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n".to_owned(),
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_owned(),
            ],
        },
        MockResponse::Json {
            status: 429,
            headers: vec![("Retry-After".to_owned(), "7".to_owned())],
            body: r#"{"error":{"message":"rate limit"}}"#.to_owned(),
        },
        MockResponse::Json {
            status: 401,
            headers: vec![],
            body: r#"{"error":{"message":"invalid x-api-key"}}"#.to_owned(),
        },
    ])
    .await;

    let provider = AnthropicProvider::new(
        server.base_url.clone(),
        "claude-sonnet-4-5",
        SecretString::new(secret),
    )
    .expect("construct provider");
    assert!(!format!("{provider:?}").contains(secret));

    let req = AiRequest::new(AiCapability::ThreadSummary, vec![AiMessage::user("hi")])
        .with_system_prompt("Be concise");
    let resp = provider.complete(&req).await.expect("complete succeeds");
    assert_eq!(resp.text, "Hello from Claude");
    assert_eq!(resp.usage.input_tokens, Some(12));
    assert_eq!(resp.usage.output_tokens, Some(5));

    let schema_req = AiRequest::new(AiCapability::EventExtraction, vec![AiMessage::user("sync")])
        .with_response_schema(JsonSchemaSpec::new(
            "calendar_event",
            serde_json::json!({
                "type": "object",
                "properties": {"title": {"type": "string"}},
                "required": ["title"]
            }),
        ));
    let structured = provider
        .complete(&schema_req)
        .await
        .expect("structured complete succeeds");
    let parsed: serde_json::Value = serde_json::from_str(&structured.text).expect("valid json");
    assert_eq!(parsed["title"], "Design Review");

    let mut stream = provider.stream(&req).await.expect("stream starts");
    let mut deltas = String::new();
    let mut final_resp = None;
    while let Some(ev) = stream.recv().await {
        match ev {
            AiStreamEvent::Delta(d) => deltas.push_str(&d),
            AiStreamEvent::Done(r) => final_resp = Some(r),
            AiStreamEvent::Error(e) => panic!("unexpected stream error: {e}"),
        }
    }
    assert_eq!(deltas, "Hello!");
    let final_resp = final_resp.expect("stream emitted Done");
    assert_eq!(final_resp.text, "Hello!");
    assert_eq!(final_resp.usage.output_tokens, Some(2));

    let rate_err = provider
        .complete(&req)
        .await
        .expect_err("429 maps to RateLimited");
    assert!(matches!(
        rate_err,
        AiError::RateLimited {
            provider: AiProviderKind::Anthropic,
            retry_after_secs: Some(7),
            ..
        }
    ));
    assert!(!format!("{rate_err}").contains(secret));

    let auth_err = provider
        .complete(&req)
        .await
        .expect_err("401 maps to AuthRequired");
    assert!(matches!(
        auth_err,
        AiError::AuthRequired {
            provider: AiProviderKind::Anthropic,
            ..
        }
    ));
    assert!(!format!("{auth_err}").contains(secret));

    let recorded = server.requests();
    assert_eq!(recorded.len(), 5);
    assert_eq!(recorded[0].method, "POST");
    assert_eq!(recorded[0].target, "/v1/messages");
    assert_eq!(
        recorded[0].headers.get("x-api-key").map(String::as_str),
        Some(secret)
    );
    assert_eq!(
        recorded[0]
            .headers
            .get("anthropic-version")
            .map(String::as_str),
        Some("2023-06-01")
    );
    let schema_body: serde_json::Value =
        serde_json::from_str(&recorded[1].body).expect("json body");
    assert_eq!(
        schema_body["output_config"]["format"]["type"],
        "json_schema"
    );
    assert!(schema_body.get("tool_choice").is_none());
}

#[tokio::test]
async fn openai_compatible_supports_byok_and_keyless_local_ollama_plus_streaming() {
    let secret = "sk-openai-secret-123";
    let server = MockHttpServer::start(vec![
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: serde_json::json!({
                "model": "llama3.2",
                "choices": [{
                    "message": {"role": "assistant", "content": "{\"ok\":true}"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 8, "completion_tokens": 4}
            })
            .to_string(),
        },
        MockResponse::Sse {
            status: 200,
            delay_per_chunk: Duration::from_millis(2),
            chunks: vec![
                "data: {\"model\":\"gpt-4.1-mini\",\"choices\":[{\"delta\":{\"content\":\"Hi \"}}]}\n\n".to_owned(),
                "data: {\"model\":\"gpt-4.1-mini\",\"choices\":[{\"delta\":{\"content\":\"there\"},\"finish_reason\":\"stop\"}]}\n\n".to_owned(),
                "data: [DONE]\n\n".to_owned(),
            ],
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: r#"{"data":[{"id":"llama3.2"}]}"#.to_owned(),
        },
    ])
    .await;

    let ollama = OpenAiCompatibleProvider::new(format!("{}/v1", server.base_url), "llama3.2", None)
        .expect("construct keyless ollama provider");

    let req = AiRequest::new(
        AiCapability::NaturalLanguageSearch,
        vec![AiMessage::user("from alice")],
    )
    .with_response_schema(JsonSchemaSpec::new(
        "search_plan",
        serde_json::json!({"type": "object"}),
    ));
    let resp = ollama
        .complete(&req)
        .await
        .expect("ollama complete succeeds");
    assert_eq!(resp.text, r#"{"ok":true}"#);

    let openai = OpenAiCompatibleProvider::new(
        format!("{}/v1", server.base_url),
        "gpt-4.1-mini",
        Some(SecretString::new(secret)),
    )
    .expect("construct keyed openai provider");
    assert!(!format!("{openai:?}").contains(secret));

    let mut stream = openai.stream(&req).await.expect("openai stream starts");
    let mut chunks = String::new();
    let mut done_text = None;
    while let Some(ev) = stream.recv().await {
        match ev {
            AiStreamEvent::Delta(d) => chunks.push_str(&d),
            AiStreamEvent::Done(r) => done_text = Some(r.text),
            AiStreamEvent::Error(e) => panic!("unexpected error: {e}"),
        }
    }
    assert_eq!(chunks, "Hi there");
    assert_eq!(done_text.as_deref(), Some("Hi there"));

    let probe = ollama.probe().await.expect("probe succeeds");
    assert!(probe.available);
    assert!(probe.authenticated);

    let recorded = server.requests();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].target, "/v1/chat/completions");
    assert!(!recorded[0].headers.contains_key("authorization"));
    let req0_body: serde_json::Value = serde_json::from_str(&recorded[0].body).expect("json");
    assert_eq!(req0_body["response_format"]["type"], "json_schema");
    assert_eq!(
        recorded[1].headers.get("authorization").map(String::as_str),
        Some("Bearer sk-openai-secret-123")
    );
    assert_eq!(recorded[2].target, "/v1/models");
}

#[tokio::test]
async fn gemini_uses_header_not_query_for_api_key_and_supports_sse_streaming() {
    let secret = "AIzaSy-secret-gemini-key-777";
    let server = MockHttpServer::start(vec![
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: serde_json::json!({
                "candidates": [{
                    "content": {"parts": [{"text": "{\"title\":\"Lunch\"}"}]},
                    "finishReason": "STOP"
                }],
                "usageMetadata": {"promptTokenCount": 14, "candidatesTokenCount": 6}
            })
            .to_string(),
        },
        MockResponse::Sse {
            status: 200,
            delay_per_chunk: Duration::from_millis(2),
            chunks: vec![
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Draft \"}]}}]}\n\n".to_owned(),
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"reply\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":9,\"candidatesTokenCount\":2}}\n\n".to_owned(),
            ],
        },
        MockResponse::Json {
            status: 403,
            headers: vec![],
            body: r#"{"error":{"message":"API key invalid"}}"#.to_owned(),
        },
    ])
    .await;

    let provider = GeminiProvider::new(
        format!("{}/v1beta", server.base_url),
        "gemini-2.5-flash",
        SecretString::new(secret),
    )
    .expect("construct gemini provider");
    assert!(!format!("{provider:?}").contains(secret));

    let req = AiRequest::new(
        AiCapability::EventExtraction,
        vec![AiMessage::user("Lunch tomorrow")],
    )
    .with_system_prompt("Extract event")
    .with_response_schema(JsonSchemaSpec::new(
        "event",
        serde_json::json!({
            "type": "object",
            "properties": {"title": {"type": "string"}}
        }),
    ));
    let resp = provider
        .complete(&req)
        .await
        .expect("gemini complete succeeds");
    assert_eq!(resp.text, r#"{"title":"Lunch"}"#);
    assert_eq!(resp.usage.input_tokens, Some(14));
    assert_eq!(resp.usage.output_tokens, Some(6));

    let mut stream = provider.stream(&req).await.expect("gemini stream starts");
    let mut text = String::new();
    while let Some(ev) = stream.recv().await {
        match ev {
            AiStreamEvent::Delta(d) => text.push_str(&d),
            AiStreamEvent::Done(r) => assert_eq!(r.text, "Draft reply"),
            AiStreamEvent::Error(e) => panic!("unexpected error: {e}"),
        }
    }
    assert_eq!(text, "Draft reply");

    let err = provider
        .complete(&req)
        .await
        .expect_err("403 maps to AuthRequired");
    assert!(matches!(
        err,
        AiError::AuthRequired {
            provider: AiProviderKind::Gemini,
            ..
        }
    ));
    assert!(!format!("{err}").contains(secret));

    let recorded = server.requests();
    assert_eq!(recorded.len(), 3);
    assert_eq!(
        recorded[0].target,
        "/v1beta/models/gemini-2.5-flash:generateContent"
    );
    assert!(!recorded[0].target.contains(secret));
    assert_eq!(
        recorded[0]
            .headers
            .get("x-goog-api-key")
            .map(String::as_str),
        Some(secret)
    );
    let body0: serde_json::Value = serde_json::from_str(&recorded[0].body).expect("json");
    assert_eq!(
        body0["generationConfig"]["responseMimeType"],
        "application/json"
    );
    assert_eq!(
        recorded[1].target,
        "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
    );
    assert!(!recorded[1].target.contains(secret));
}

#[tokio::test]
async fn runtime_with_default_factory_makes_zero_http_calls_when_disabled_and_routes_when_enabled()
{
    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct Reply {
        answer: String,
    }

    let server = MockHttpServer::start(vec![MockResponse::Json {
        status: 200,
        headers: vec![],
        body: serde_json::json!({
            "model": "llama3.2",
            "choices": [{
                "message": {"role": "assistant", "content": "{\"answer\":\"42\"}"},
                "finish_reason": "stop"
            }]
        })
        .to_string(),
    }])
    .await;

    let mut settings = AiSettings {
        provider: AiProviderConfig::OpenAiCompatible {
            base_url: format!("{}/v1", server.base_url),
            model: "llama3.2".to_owned(),
            credential_key: None,
            requires_api_key: false,
        },
        ..Default::default()
    };

    let runtime = AiRuntime::new(settings.clone(), Arc::new(NoCredentials));
    let req = AiRequest::new(
        AiCapability::NaturalLanguageSearch,
        vec![AiMessage::user("test")],
    );
    assert!(matches!(
        runtime.complete_structured::<Reply>(&req).await,
        Err(AiError::Disabled)
    ));
    assert!(server.requests().is_empty());

    settings.enabled = true;
    runtime.update_settings(settings);
    let structured = runtime
        .complete_structured::<Reply>(&req)
        .await
        .expect("enabled runtime succeeds");
    assert_eq!(
        structured.value,
        Reply {
            answer: "42".to_owned()
        }
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn provider_request_timeout_maps_to_timeout_error() {
    let server = MockHttpServer::start(vec![MockResponse::DelayedJson {
        status: 200,
        delay: Duration::from_millis(300),
        body: "{}".to_owned(),
    }])
    .await;

    let creds = Arc::new(StaticCredentialStore::new().with_credential("openai", "sk-key"));
    let settings = AiSettings {
        enabled: true,
        provider: AiProviderConfig::OpenAiCompatible {
            base_url: format!("{}/v1", server.base_url),
            model: "gpt-4.1-mini".to_owned(),
            credential_key: Some("openai".to_owned()),
            requires_api_key: true,
        },
        ..Default::default()
    };
    let runtime = AiRuntime::new(settings, creds);
    let req = AiRequest::new(AiCapability::ComposeAssist, vec![AiMessage::user("slow")])
        .with_timeout_ms(50);
    let err = runtime.complete(&req).await.expect_err("should time out");
    assert!(matches!(
        err,
        AiError::Timeout {
            provider: AiProviderKind::OpenAiCompatible
        }
    ));
}

#[tokio::test]
async fn anthropic_5_6_uses_output_config_and_omits_temperature_and_tool_choice() {
    let server = MockHttpServer::start(vec![MockResponse::Json {
        status: 200,
        headers: vec![],
        body: serde_json::json!({
            "id": "msg_56",
            "model": "claude-sonnet-5-6",
            "stop_reason": "end_turn",
            "content": [{"type": "text", "text": "{\"title\":\"Budget Sync\"}"}],
            "usage": {"input_tokens": 20, "output_tokens": 10}
        })
        .to_string(),
    }])
    .await;

    let provider = AnthropicProvider::new(
        server.base_url.clone(),
        "claude-sonnet-5-6",
        SecretString::new("sk-ant-56"),
    )
    .expect("construct provider");
    let req = AiRequest::new(AiCapability::EventExtraction, vec![AiMessage::user("sync")])
        .with_temperature(0.2)
        .with_response_schema(JsonSchemaSpec::new(
            "calendar_event",
            serde_json::json!({
                "type": "object",
                "properties": {"title": {"type": ["string", "null"]}},
                "required": ["title"]
            }),
        ));

    let resp = provider.complete(&req).await.expect("complete succeeds");
    assert_eq!(resp.text, r#"{"title":"Budget Sync"}"#);

    let body: serde_json::Value =
        serde_json::from_str(&server.requests()[0].body).expect("json body");
    assert_eq!(body["max_tokens"], 16_384);
    assert!(
        body.get("temperature").is_none(),
        "5.6 models must not receive temperature"
    );
    assert!(
        body.get("tool_choice").is_none(),
        "structured output must not use forced tool_choice"
    );
    assert!(
        body.get("tools").is_none(),
        "structured output must not inject synthetic tools"
    );
    assert_eq!(body["output_config"]["format"]["type"], "json_schema");
    assert_eq!(
        body["output_config"]["format"]["schema"]["additionalProperties"],
        false
    );
}

#[tokio::test]
async fn openai_gpt5_omits_temperature_and_providers_refuse_http_redirects() {
    let server = MockHttpServer::start(vec![
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: serde_json::json!({
                "model": "gpt-5.2",
                "choices": [{
                    "message": {"role": "assistant", "content": "ok"},
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 307,
            headers: vec![("Location".to_owned(), "http://127.0.0.1:9/evil".to_owned())],
            body: r#"{"error":{"message":"redirect"}}"#.to_owned(),
        },
    ])
    .await;

    let provider = OpenAiCompatibleProvider::new(
        format!("{}/v1", server.base_url),
        "gpt-5.2",
        Some(SecretString::new("sk-gpt5")),
    )
    .expect("provider");
    let req = AiRequest::new(AiCapability::ComposeAssist, vec![AiMessage::user("hi")])
        .with_temperature(0.4);
    provider.complete(&req).await.expect("gpt-5.2 completes");

    let req0_body: serde_json::Value =
        serde_json::from_str(&server.requests()[0].body).expect("json");
    assert!(
        req0_body.get("temperature").is_none(),
        "gpt-5.x must not receive temperature"
    );

    let redirect_err = provider
        .complete(&req)
        .await
        .expect_err("307 redirect must be refused");
    assert!(matches!(
        redirect_err,
        AiError::ProviderHttp { status: 307, .. }
    ));
}

#[tokio::test]
async fn gemini_uses_response_and_parameters_json_schema_fields() {
    let server = MockHttpServer::start(vec![
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: serde_json::json!({
                "candidates": [{
                    "content": {"parts": [{"text": "{\"title\":null}"}]},
                    "finishReason": "STOP"
                }]
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: serde_json::json!({
                "candidates": [{
                    "content": {"parts": [{"text": "Done"}]},
                    "finishReason": "STOP"
                }]
            })
            .to_string(),
        },
    ])
    .await;

    let provider = GeminiProvider::new(
        format!("{}/v1beta", server.base_url),
        "gemini-3-flash-preview",
        SecretString::new("AIza-schema"),
    )
    .expect("provider");

    let req = AiRequest::new(AiCapability::EventExtraction, vec![AiMessage::user("none")])
        .with_response_schema(JsonSchemaSpec::new(
            "event",
            serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {"title": {"type": ["string", "null"]}}
            }),
        ));
    provider.complete(&req).await.expect("structured complete");

    let turn_req = pigeon_ai::ProviderToolTurnRequest {
        capability: AiCapability::SidebarChat,
        system_prompt: Some("Help".to_owned()),
        messages: vec![pigeon_ai::ChatTranscriptMessage::User {
            content: "search".to_owned(),
        }],
        message_images: Default::default(),
        tools: vec![pigeon_ai::ToolDefinition {
            name: "search_mail".to_owned(),
            description: "Search".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {"query": {"type": "string"}}
            }),
            safety: pigeon_ai::ToolSafety::ReadOnly,
        }],
        max_tokens: None,
        temperature: None,
        timeout_ms: None,
    };
    provider
        .complete_tool_turn(&turn_req)
        .await
        .expect("tool turn complete");

    let reqs = server.requests();
    let structured_body: serde_json::Value = serde_json::from_str(&reqs[0].body).expect("json");
    assert_eq!(
        structured_body["generationConfig"]["responseMimeType"],
        "application/json"
    );
    assert!(
        structured_body["generationConfig"]
            .get("responseJsonSchema")
            .is_some(),
        "Gemini must send responseJsonSchema"
    );
    assert!(
        structured_body["generationConfig"]
            .get("responseSchema")
            .is_none(),
        "Gemini must not mix responseSchema with JSON Schema"
    );

    let tool_body: serde_json::Value = serde_json::from_str(&reqs[1].body).expect("json");
    let decl = &tool_body["tools"][0]["functionDeclarations"][0];
    assert!(
        decl.get("parametersJsonSchema").is_some(),
        "Gemini tool declarations must use parametersJsonSchema"
    );
    assert!(
        decl.get("parameters").is_none(),
        "Gemini must not send OpenAPI parameters with additionalProperties"
    );
}

#[tokio::test]
async fn sse_streaming_preserves_multibyte_hangul_split_across_tcp_chunks() {
    let full_sse = "data: {\"model\":\"gpt-5.2\",\"choices\":[{\"delta\":{\"content\":\"한글 테스트\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let raw = full_sse.as_bytes();
    let hangul_pos = full_sse.find("한글").expect("hangul offset");
    let split1 = hangul_pos + 1;
    let split2 = hangul_pos + 4;

    let server = MockHttpServer::start(vec![MockResponse::SseBytes {
        status: 200,
        delay_per_chunk: Duration::from_millis(1),
        chunks: vec![
            raw[..split1].to_vec(),
            raw[split1..split2].to_vec(),
            raw[split2..].to_vec(),
        ],
    }])
    .await;

    let provider =
        OpenAiCompatibleProvider::new(format!("{}/v1", server.base_url), "gpt-5.2", None)
            .expect("provider");
    let req = AiRequest::new(AiCapability::ComposeAssist, vec![AiMessage::user("korean")]);
    let mut stream = provider.stream(&req).await.expect("stream starts");
    let mut collected = String::new();
    while let Some(ev) = stream.recv().await {
        match ev {
            AiStreamEvent::Delta(d) => collected.push_str(&d),
            AiStreamEvent::Done(resp) => assert_eq!(resp.text, "한글 테스트"),
            AiStreamEvent::Error(err) => panic!("unexpected stream error: {err}"),
        }
    }
    assert_eq!(collected, "한글 테스트");
}

#[tokio::test]
async fn anthropic_max_tokens_stop_reason_fails_on_truncated_structured_or_empty_tool_turn() {
    let server = MockHttpServer::start(vec![
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: serde_json::json!({
                "id": "msg_trunc_struct",
                "model": "claude-sonnet-5-6",
                "stop_reason": "max_tokens",
                "content": [{"type": "text", "text": "{\"title\":\"Cut off"}],
                "usage": {"input_tokens": 50, "output_tokens": 16384}
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: serde_json::json!({
                "id": "msg_trunc_empty",
                "model": "claude-opus-5-6",
                "stop_reason": "max_tokens",
                "content": [{"type": "thinking", "thinking": "long reasoning..."}],
                "usage": {"input_tokens": 80, "output_tokens": 16384}
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: serde_json::json!({
                "id": "msg_trunc_tool",
                "model": "claude-sonnet-5-6",
                "stop_reason": "max_tokens",
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_trunc",
                    "name": "draft_email",
                    "input": {}
                }],
                "usage": {"input_tokens": 80, "output_tokens": 16384}
            })
            .to_string(),
        },
    ])
    .await;

    let provider = AnthropicProvider::new(
        server.base_url.clone(),
        "claude-sonnet-5-6",
        SecretString::new("sk-ant-trunc"),
    )
    .expect("construct provider");

    let struct_req = AiRequest::new(AiCapability::EventExtraction, vec![AiMessage::user("sync")])
        .with_response_schema(JsonSchemaSpec::new(
            "event",
            serde_json::json!({
                "type": "object",
                "properties": {"title": {"type": "string"}},
                "required": ["title"]
            }),
        ));
    let err = provider
        .complete(&struct_req)
        .await
        .expect_err("truncated structured output must fail");
    assert!(matches!(err, AiError::StructuredOutputInvalid { .. }));

    let tool_req = pigeon_ai::ProviderToolTurnRequest {
        capability: AiCapability::SidebarChat,
        system_prompt: None,
        messages: vec![pigeon_ai::ChatTranscriptMessage::User {
            content: "Check mail".to_owned(),
        }],
        message_images: Default::default(),
        tools: vec![],
        max_tokens: None,
        temperature: None,
        timeout_ms: None,
    };
    let empty_err = provider
        .complete_tool_turn(&tool_req)
        .await
        .expect_err("empty max_tokens tool turn must fail");
    assert!(matches!(empty_err, AiError::StructuredOutputInvalid { .. }));

    let tool_err = provider
        .complete_tool_turn(&tool_req)
        .await
        .expect_err("truncated tool call must fail");
    assert!(matches!(tool_err, AiError::StructuredOutputInvalid { .. }));

    let reqs = server.requests();
    for req in &reqs {
        let body: serde_json::Value = serde_json::from_str(&req.body).expect("json");
        assert_eq!(body["max_tokens"], 16_384);
    }
}

#[tokio::test]
async fn gemini_preserves_and_echoes_thought_signature_on_tool_calls() {
    let server = MockHttpServer::start(vec![
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: serde_json::json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{
                            "functionCall": {
                                "name": "search_mail",
                                "args": {"query": "invoice"}
                            },
                            "thoughtSignature": "SIG_ABC"
                        }]
                    },
                    "finishReason": "STOP"
                }]
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: serde_json::json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{"text": "Found invoice"}]
                    },
                    "finishReason": "STOP"
                }]
            })
            .to_string(),
        },
    ])
    .await;

    let provider = GeminiProvider::new(
        format!("{}/v1beta", server.base_url),
        "gemini-3-flash-preview",
        SecretString::new("AIza-thought-sig"),
    )
    .expect("provider");

    let turn1_req = pigeon_ai::ProviderToolTurnRequest {
        capability: AiCapability::SidebarChat,
        system_prompt: None,
        messages: vec![pigeon_ai::ChatTranscriptMessage::User {
            content: "Find my invoice".to_owned(),
        }],
        message_images: Default::default(),
        tools: vec![],
        max_tokens: None,
        temperature: None,
        timeout_ms: None,
    };
    let turn1 = provider
        .complete_tool_turn(&turn1_req)
        .await
        .expect("turn 1 succeeds");
    assert_eq!(turn1.tool_calls.len(), 1);
    let first_call_id = turn1.tool_calls[0].call_id.clone();
    assert!(
        first_call_id.starts_with("gemini_call_"),
        "unexpected synthetic call_id: {first_call_id}"
    );
    assert_eq!(
        turn1.tool_calls[0].thought_signature.as_deref(),
        Some("SIG_ABC")
    );

    let turn2_req = pigeon_ai::ProviderToolTurnRequest {
        capability: AiCapability::SidebarChat,
        system_prompt: None,
        messages: vec![
            pigeon_ai::ChatTranscriptMessage::User {
                content: "Find my invoice".to_owned(),
            },
            pigeon_ai::ChatTranscriptMessage::Assistant {
                text: String::new(),
                tool_calls: turn1.tool_calls,
            },
            pigeon_ai::ChatTranscriptMessage::ToolResult(pigeon_ai::ToolResultMessage {
                call_id: first_call_id,
                tool_name: "search_mail".to_owned(),
                content: serde_json::json!({"threads": []}),
                is_error: false,
            }),
        ],
        message_images: Default::default(),
        tools: vec![],
        max_tokens: None,
        temperature: None,
        timeout_ms: None,
    };
    let turn2 = provider
        .complete_tool_turn(&turn2_req)
        .await
        .expect("turn 2 succeeds");
    assert_eq!(turn2.text, "Found invoice");

    let req2_body: serde_json::Value =
        serde_json::from_str(&server.requests()[1].body).expect("json");
    assert_eq!(
        req2_body["contents"][1]["parts"][0]["thoughtSignature"],
        "SIG_ABC"
    );
}

#[tokio::test]
async fn gemini_consecutive_tool_turns_emit_distinct_synthetic_call_ids() {
    let make_response = || MockResponse::Json {
        status: 200,
        headers: vec![],
        body: serde_json::json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [{
                        "functionCall": {
                            "name": "search_mail",
                            "args": {"query": "invoice"}
                        }
                    }]
                },
                "finishReason": "STOP"
            }]
        })
        .to_string(),
    };
    let server = MockHttpServer::start(vec![make_response(), make_response()]).await;
    let provider = GeminiProvider::new(
        format!("{}/v1beta", server.base_url),
        "gemini-3-flash-preview",
        SecretString::new("AIza-test"),
    )
    .expect("gemini provider");

    let req = pigeon_ai::ProviderToolTurnRequest {
        capability: AiCapability::SidebarChat,
        system_prompt: None,
        messages: vec![pigeon_ai::ChatTranscriptMessage::User {
            content: "Search".to_owned(),
        }],
        message_images: Default::default(),
        tools: vec![],
        max_tokens: None,
        temperature: None,
        timeout_ms: None,
    };
    let first = provider
        .complete_tool_turn(&req)
        .await
        .expect("first turn succeeds");
    let second = provider
        .complete_tool_turn(&req)
        .await
        .expect("second turn succeeds");
    assert_ne!(
        first.tool_calls[0].call_id, second.tool_calls[0].call_id,
        "synthetic Gemini call IDs must be globally unique across turns"
    );
}

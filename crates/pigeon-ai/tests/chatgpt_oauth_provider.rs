mod common;

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{MockHttpServer, MockResponse, RecordedRequest};
use pigeon_ai::{
    AiCapability, AiError, AiMessage, AiProvider, AiProviderConfig, AiProviderKind, AiRequest,
    AiRole, AiRuntime, AiSettings, AiStreamEvent, ChatGptOAuthCredentials, ChatGptOAuthProvider,
    ChatTranscriptMessage, JsonSchemaSpec, ProviderToolTurnRequest, SIWC_CLIENT_ID_ENV,
    SecretString, SiwcAuthConfig, SiwcAuthFlow, StaticCredentialStore, ToolDefinition,
    ToolResultMessage, ToolSafety, resolve_siwc_client_id_from_lookup,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use url::Url;

const UNSUPPORTED_SIWC_RESPONSE_FIELDS: &[&str] = &[
    "max_output_tokens",
    "max_tool_calls",
    "temperature",
    "top_p",
    "top_logprobs",
    "metadata",
    "user",
    "truncation",
    "background",
    "conversation",
    "moderation",
    "safety_identifier",
    "prompt_cache_retention",
];

fn validate_siwc_responses_request(req: &RecordedRequest) -> Result<(), String> {
    if req.target != "/v1/responses" {
        return Ok(());
    }
    let body: serde_json::Value =
        serde_json::from_str(&req.body).map_err(|err| format!("invalid JSON body: {err}"))?;
    let obj = body
        .as_object()
        .ok_or_else(|| "request body must be a JSON object".to_owned())?;

    if obj.get("store") != Some(&serde_json::Value::Bool(false)) {
        return Err("SIWC /v1/responses requires store=false".to_owned());
    }
    if obj.get("stream") != Some(&serde_json::Value::Bool(true)) {
        return Err("SIWC /v1/responses requires stream=true".to_owned());
    }
    for &field in UNSUPPORTED_SIWC_RESPONSE_FIELDS {
        if obj.contains_key(field) {
            return Err(format!("SIWC /v1/responses forbids field `{field}`"));
        }
    }
    if let Some(input) = obj.get("input").and_then(|v| v.as_array()) {
        for item in input {
            if item.get("role").and_then(|v| v.as_str()) == Some("system") {
                return Err("SIWC /v1/responses forbids role=system in input".to_owned());
            }
        }
    }
    Ok(())
}

fn validate_siwc_authorize_url(url_str: &str) -> Result<(), String> {
    let params = query_map(url_str);
    let client_id = params
        .get("client_id")
        .map(String::as_str)
        .ok_or_else(|| "missing client_id".to_owned())?;
    let has_host_id = params
        .get("ext_agent_host_id")
        .is_some_and(|v| !v.trim().is_empty());
    if !has_host_id {
        return Err("missing ext_agent_host_id".to_owned());
    }
    if client_id.starts_with("oaiapp_") {
        if params.contains_key("agent_name_hint") {
            return Err("oaiapp_* re-auth must omit agent_name_hint".to_owned());
        }
    } else if client_id == "dynamic_agent_client" {
        if params.get("agent_name_hint").map(String::as_str) != Some("Pigeon") {
            return Err("dynamic_agent_client must send agent_name_hint=Pigeon".to_owned());
        }
    } else {
        return Err(format!("unexpected client_id `{client_id}`"));
    }
    Ok(())
}

fn sse_text_response(text: &str, model: &str, usage: Option<(u64, u64)>) -> MockResponse {
    let mut completed_resp = serde_json::json!({
        "id": "resp_sse",
        "model": model,
        "status": "completed",
        "output": [{
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text}]
        }]
    });
    if let Some((inp, out)) = usage {
        completed_resp["usage"] = serde_json::json!({
            "input_tokens": inp,
            "output_tokens": out
        });
    }
    let delta_event = serde_json::json!({
        "type": "response.output_text.delta",
        "delta": text
    });
    let completed_event = serde_json::json!({
        "type": "response.completed",
        "response": completed_resp
    });
    MockResponse::Sse {
        status: 200,
        delay_per_chunk: Duration::ZERO,
        chunks: vec![
            format!("event: response.output_text.delta\ndata: {delta_event}\n\n"),
            format!("event: response.completed\ndata: {completed_event}\n\n"),
        ],
    }
}

fn query_map(url_str: &str) -> std::collections::HashMap<String, String> {
    let parsed = Url::parse(url_str).expect("valid url");
    parsed
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn form_map(body: &str) -> std::collections::HashMap<String, String> {
    url::form_urlencoded::parse(body.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

#[tokio::test]
async fn siwc_first_login_uses_dynamic_client_exchanges_pkce_and_persists_oaiapp_client_id() {
    let token_server = MockHttpServer::start(vec![MockResponse::Json {
        status: 200,
        headers: vec![],
        body: serde_json::json!({
            "access_token": "eyJ-chatgpt-access-secret-1",
            "refresh_token": "rt-chatgpt-refresh-secret-1",
            "expires_in": 3600,
            "token_type": "Bearer"
        })
        .to_string(),
    }])
    .await;

    let mut cfg = SiwcAuthConfig::new("urn:uuid:11111111-2222-3333-4444-555555555555");
    cfg.auth_base_url = token_server.base_url.clone();
    cfg.api_base_url = format!("{}/v1", token_server.base_url);

    let flow = SiwcAuthFlow::start(cfg).await.expect("start loopback flow");
    let authorize_url = flow.authorize_url().to_owned();
    let redirect_uri = flow.redirect_uri().to_owned();
    let state = flow.state().to_owned();

    assert!(redirect_uri.starts_with("http://127.0.0.1:"));
    assert!(redirect_uri.ends_with("/callback"));

    let params = query_map(&authorize_url);
    assert_eq!(
        params.get("client_id").map(String::as_str),
        Some("dynamic_agent_client")
    );
    assert_eq!(
        params.get("agent_name_hint").map(String::as_str),
        Some("Pigeon")
    );
    assert_eq!(
        params.get("ext_agent_host_id").map(String::as_str),
        Some("urn:uuid:11111111-2222-3333-4444-555555555555")
    );
    assert_eq!(
        params.get("response_type").map(String::as_str),
        Some("code")
    );
    assert_eq!(
        params.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    assert_eq!(
        params.get("scope").map(String::as_str),
        Some("openid profile email offline_access resource.invoke chatgpt.tokens.use.direct")
    );
    assert_eq!(
        params.get("resource").map(String::as_str),
        Some("https://api.openai.com/v1")
    );
    let challenge = params
        .get("code_challenge")
        .cloned()
        .expect("code_challenge present");

    let wait_handle = tokio::spawn(flow.wait_for_callback(Duration::from_secs(5)));

    let callback_url =
        format!("{redirect_uri}?code=auth-code-xyz&state={state}&client_id=oaiapp_pigeon_12345");
    let callback_resp = reqwest::get(&callback_url)
        .await
        .expect("send loopback callback");
    assert_eq!(callback_resp.status().as_u16(), 200);
    let html = callback_resp.text().await.expect("read callback html");
    assert!(html.contains("Signed in to Pigeon. You can close this tab."));

    let creds = wait_handle
        .await
        .expect("join wait")
        .expect("oauth exchange succeeds");
    assert_eq!(creds.client_id, "oaiapp_pigeon_12345");
    assert_eq!(creds.access_token.expose(), "eyJ-chatgpt-access-secret-1");
    assert_eq!(
        creds.refresh_token.as_ref().map(SecretString::expose),
        Some("rt-chatgpt-refresh-secret-1")
    );
    assert!(creds.expires_at.is_some());

    let debug_text = format!("{creds:?}");
    assert!(!debug_text.contains("eyJ-chatgpt-access-secret-1"));
    assert!(!debug_text.contains("rt-chatgpt-refresh-secret-1"));

    let recorded = token_server.requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].method, "POST");
    assert_eq!(recorded[0].target, "/api/accounts/oauth/token");
    let form = form_map(&recorded[0].body);
    assert_eq!(
        form.get("grant_type").map(String::as_str),
        Some("authorization_code")
    );
    assert_eq!(
        form.get("client_id").map(String::as_str),
        Some("oaiapp_pigeon_12345")
    );
    assert_eq!(form.get("code").map(String::as_str), Some("auth-code-xyz"));
    assert_eq!(
        form.get("redirect_uri").map(String::as_str),
        Some(redirect_uri.as_str())
    );
    assert_eq!(
        form.get("resource").map(String::as_str),
        Some("https://api.openai.com/v1")
    );
    let verifier = form.get("code_verifier").expect("code_verifier sent");
    let expected_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    assert_eq!(expected_challenge, challenge);
}

#[tokio::test]
async fn siwc_reuses_persisted_oaiapp_client_id_and_rejects_state_mismatch_or_dynamic_client_id() {
    let mut reuse_cfg = SiwcAuthConfig::new("urn:uuid:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
    reuse_cfg.existing_client_id = Some("oaiapp_existing_987".to_owned());
    let reuse_flow = SiwcAuthFlow::start(reuse_cfg)
        .await
        .expect("start reuse flow");
    let reuse_params = query_map(reuse_flow.authorize_url());
    assert_eq!(
        reuse_params.get("client_id").map(String::as_str),
        Some("oaiapp_existing_987")
    );
    assert!(!reuse_params.contains_key("agent_name_hint"));
    assert_eq!(
        reuse_params.get("ext_agent_host_id").map(String::as_str),
        Some("urn:uuid:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")
    );
    validate_siwc_authorize_url(reuse_flow.authorize_url()).expect("valid SIWC re-auth URL");

    let redirect_uri = reuse_flow.redirect_uri().to_owned();
    let wait_handle = tokio::spawn(reuse_flow.wait_for_callback(Duration::from_secs(5)));
    let bad_state_resp = reqwest::get(format!("{redirect_uri}?code=abc&state=wrong-state"))
        .await
        .expect("send bad state");
    assert_eq!(bad_state_resp.status().as_u16(), 400);
    let err = wait_handle
        .await
        .expect("join")
        .expect_err("state mismatch must fail closed");
    assert!(matches!(
        err,
        AiError::AuthRequired {
            provider: AiProviderKind::ChatGptOAuth,
            ..
        }
    ));

    let dynamic_cfg = SiwcAuthConfig::new("urn:uuid:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
    let dynamic_flow = SiwcAuthFlow::start(dynamic_cfg)
        .await
        .expect("start dynamic flow");
    let redirect_uri_2 = dynamic_flow.redirect_uri().to_owned();
    let state_2 = dynamic_flow.state().to_owned();
    let wait_handle_2 = tokio::spawn(dynamic_flow.wait_for_callback(Duration::from_secs(5)));
    let bad_client_resp = reqwest::get(format!(
        "{redirect_uri_2}?code=abc&state={state_2}&client_id=dynamic_agent_client"
    ))
    .await
    .expect("send dynamic client_id callback");
    assert_eq!(bad_client_resp.status().as_u16(), 400);
    let err_2 = wait_handle_2
        .await
        .expect("join")
        .expect_err("dynamic_agent_client must never be persisted");
    assert!(matches!(
        err_2,
        AiError::AuthRequired {
            provider: AiProviderKind::ChatGptOAuth,
            ..
        }
    ));
}

#[tokio::test]
async fn chatgpt_oauth_provider_refresh_models_responses_stream_structured_and_tools_with_store_false()
 {
    let server = MockHttpServer::start_with_validator(
        vec![
            MockResponse::Json {
                status: 200,
                headers: vec![],
                body: serde_json::json!({
                    "access_token": "eyJ-rotated-access-2",
                    "refresh_token": "rt-rotated-refresh-2",
                    "expires_in": 7200
                })
                .to_string(),
            },
            MockResponse::Json {
                status: 200,
                headers: vec![],
                body: serde_json::json!({
                    "data": [
                        {"id": "gpt-5", "visibility": "list", "owned_by": "openai"},
                        {"id": "gpt-5-hidden", "visibility": "hide", "owned_by": "openai"},
                        {"id": "gpt-4.1-mini", "owned_by": "openai"}
                    ]
                })
                .to_string(),
            },
            sse_text_response(r#"{"title":"Budget Review"}"#, "gpt-5", Some((18, 9))),
            MockResponse::Sse {
                status: 200,
                delay_per_chunk: Duration::from_millis(2),
                chunks: vec![
                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello \"}\n\n".to_owned(),
                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Pigeon\"}\n\n".to_owned(),
                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-5\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":4}}}\n\n".to_owned(),
                ],
            },
            MockResponse::Sse {
                status: 200,
                delay_per_chunk: Duration::ZERO,
                chunks: vec![
                    "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_search_1\",\"name\":\"search_mail\",\"arguments\":\"\"}}\n\n".to_owned(),
                    "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_1\",\"delta\":\"{\\\"query\\\":\"}\n\n".to_owned(),
                    "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_1\",\"delta\":\"\\\"invoice\\\"}\"}\n\n".to_owned(),
                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_2\",\"model\":\"gpt-5\",\"status\":\"completed\",\"output\":[{\"type\":\"function_call\",\"call_id\":\"call_search_1\",\"name\":\"search_mail\",\"arguments\":\"{\\\"query\\\":\\\"invoice\\\"}\"}],\"usage\":{\"input_tokens\":25,\"output_tokens\":11}}}\n\n".to_owned(),
                ],
            },
        ],
        validate_siwc_responses_request,
    )
    .await;

    let initial_creds = ChatGptOAuthCredentials {
        access_token: SecretString::new("eyJ-initial-access-1"),
        refresh_token: Some(SecretString::new("rt-initial-refresh-1")),
        client_id: "oaiapp_pigeon_12345".to_owned(),
        expires_at: None,
        account_email: None,
    };

    let provider = ChatGptOAuthProvider::new(
        server.base_url.clone(),
        format!("{}/v1", server.base_url),
        "gpt-5",
        initial_creds,
    )
    .expect("construct provider");
    assert!(!format!("{provider:?}").contains("eyJ-initial-access-1"));
    assert!(!format!("{provider:?}").contains("rt-initial-refresh-1"));

    let rotated = provider.refresh_tokens().await.expect("refresh succeeds");
    assert_eq!(rotated.access_token.expose(), "eyJ-rotated-access-2");
    assert_eq!(
        rotated.refresh_token.as_ref().map(SecretString::expose),
        Some("rt-rotated-refresh-2")
    );

    let models = provider.list_models().await.expect("list models succeeds");
    let model_ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(model_ids, vec!["gpt-5", "gpt-4.1-mini"]);

    let structured_req = AiRequest::new(
        AiCapability::EventExtraction,
        vec![AiMessage::user("Budget review tomorrow")],
    )
    .with_system_prompt("Extract event")
    .with_response_schema(JsonSchemaSpec::new(
        "calendar_event",
        serde_json::json!({
            "type": "object",
            "properties": {"title": {"type": "string"}},
            "required": ["title"],
            "additionalProperties": false
        }),
    ));
    let structured_resp = provider
        .complete(&structured_req)
        .await
        .expect("structured complete succeeds");
    assert_eq!(structured_resp.text, r#"{"title":"Budget Review"}"#);
    assert_eq!(structured_resp.usage.input_tokens, Some(18));
    assert_eq!(structured_resp.usage.output_tokens, Some(9));

    let stream_req = AiRequest::new(AiCapability::ComposeAssist, vec![AiMessage::user("greet")]);
    let mut stream = provider.stream(&stream_req).await.expect("stream starts");
    let mut deltas = String::new();
    let mut done_resp = None;
    while let Some(ev) = stream.recv().await {
        match ev {
            AiStreamEvent::Delta(d) => deltas.push_str(&d),
            AiStreamEvent::Done(r) => done_resp = Some(r),
            AiStreamEvent::Error(e) => panic!("unexpected stream error: {e}"),
        }
    }
    assert_eq!(deltas, "Hello Pigeon");
    let done_resp = done_resp.expect("Done emitted");
    assert_eq!(done_resp.text, "Hello Pigeon");
    assert_eq!(done_resp.usage.output_tokens, Some(4));

    let tool_turn = provider
        .complete_tool_turn(&ProviderToolTurnRequest {
            capability: AiCapability::SidebarChat,
            system_prompt: Some("Use tools".to_owned()),
            messages: vec![
                ChatTranscriptMessage::User {
                    content: "Find invoice emails".to_owned(),
                },
                ChatTranscriptMessage::ToolResult(ToolResultMessage {
                    call_id: "prev_call".to_owned(),
                    tool_name: "list_folders".to_owned(),
                    content: serde_json::json!({"folders": ["INBOX"]}),
                    is_error: false,
                }),
            ],
            message_images: Default::default(),
            tools: vec![ToolDefinition {
                name: "search_mail".to_owned(),
                description: "Search emails".to_owned(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {"query": {"type": "string"}}
                }),
                safety: ToolSafety::ReadOnly,
            }],
            max_tokens: Some(512),
            temperature: Some(0.2),
            timeout_ms: Some(10_000),
        })
        .await
        .expect("tool turn succeeds");
    assert_eq!(tool_turn.tool_calls.len(), 1);
    assert_eq!(tool_turn.tool_calls[0].call_id, "call_search_1");
    assert_eq!(tool_turn.tool_calls[0].name, "search_mail");
    assert_eq!(
        tool_turn.tool_calls[0].arguments,
        serde_json::json!({"query": "invoice"})
    );

    let recorded = server.requests();
    assert_eq!(recorded.len(), 5);

    let refresh_form = form_map(&recorded[0].body);
    assert_eq!(
        refresh_form.get("grant_type").map(String::as_str),
        Some("refresh_token")
    );
    assert_eq!(
        refresh_form.get("refresh_token").map(String::as_str),
        Some("rt-initial-refresh-1")
    );

    assert_eq!(recorded[1].target, "/v1/models");
    assert_eq!(
        recorded[1].headers.get("authorization").map(String::as_str),
        Some("Bearer eyJ-rotated-access-2")
    );

    assert_eq!(recorded[2].target, "/v1/responses");
    let structured_body: serde_json::Value =
        serde_json::from_str(&recorded[2].body).expect("json body");
    assert_eq!(structured_body["store"], false);
    assert_eq!(structured_body["stream"], true);
    assert_eq!(structured_body["text"]["format"]["type"], "json_schema");
    assert_eq!(structured_body["text"]["format"]["name"], "calendar_event");
    assert_eq!(structured_body["text"]["format"]["strict"], true);

    let stream_body: serde_json::Value =
        serde_json::from_str(&recorded[3].body).expect("json body");
    assert_eq!(stream_body["store"], false);
    assert_eq!(stream_body["stream"], true);

    let tool_body: serde_json::Value = serde_json::from_str(&recorded[4].body).expect("json body");
    assert_eq!(tool_body["store"], false);
    assert_eq!(tool_body["stream"], true);
    assert!(tool_body.get("max_output_tokens").is_none());
    assert!(tool_body.get("temperature").is_none());
    assert_eq!(tool_body["tools"][0]["type"], "function");
    assert_eq!(tool_body["tools"][0]["name"], "search_mail");
}

#[tokio::test]
async fn runtime_wires_chatgpt_oauth_config_and_respects_kill_switch() {
    let server = MockHttpServer::start_with_validator(
        vec![sse_text_response("Runtime OK", "gpt-5", None)],
        validate_siwc_responses_request,
    )
    .await;

    let creds = ChatGptOAuthCredentials {
        access_token: SecretString::new("eyJ-runtime-token"),
        refresh_token: None,
        client_id: "oaiapp_runtime_1".to_owned(),
        expires_at: None,
        account_email: None,
    };
    let secret_json = creds.to_secret_json().expect("serialize creds");
    let store =
        Arc::new(StaticCredentialStore::new().with_credential("chatgpt_oauth", secret_json));

    let mut settings = AiSettings {
        enabled: false,
        provider: AiProviderConfig::ChatGptOAuth {
            auth_base_url: server.base_url.clone(),
            api_base_url: format!("{}/v1", server.base_url),
            model: "gpt-5".to_owned(),
            credential_key: "chatgpt_oauth".to_owned(),
        },
        ..Default::default()
    };

    let runtime = AiRuntime::new(settings.clone(), store);
    let req = AiRequest::new(AiCapability::ThreadSummary, vec![AiMessage::user("sum")]);
    assert!(matches!(
        runtime.complete(&req).await,
        Err(AiError::Disabled)
    ));
    assert!(server.requests().is_empty());

    settings.enabled = true;
    runtime.update_settings(settings);
    let resp = runtime.complete(&req).await.expect("enabled runtime works");
    assert_eq!(resp.text, "Runtime OK");
}

#[tokio::test]
async fn chatgpt_oauth_single_flight_refresh_and_function_call_delta_stream() {
    let server = MockHttpServer::start(vec![
        MockResponse::DelayedJson {
            status: 200,
            delay: Duration::from_millis(60),
            body: serde_json::json!({
                "access_token": "eyJ-single-flight-rotated",
                "refresh_token": "rt-single-flight-rotated",
                "expires_in": 3600
            })
            .to_string(),
        },
        MockResponse::Sse {
            status: 200,
            delay_per_chunk: Duration::from_millis(2),
            chunks: vec![
                "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{\\\"q\\\":\"}\n\n".to_owned(),
                "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"\\\"tax\\\"}\"}\n\n".to_owned(),
                "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-5\",\"status\":\"completed\"}}\n\n".to_owned(),
            ],
        },
    ])
    .await;

    let provider = Arc::new(
        ChatGptOAuthProvider::new(
            server.base_url.clone(),
            format!("{}/v1", server.base_url),
            "gpt-5",
            ChatGptOAuthCredentials {
                access_token: SecretString::new("eyJ-stale-token"),
                refresh_token: Some(SecretString::new("rt-once")),
                client_id: "oaiapp_single_flight".to_owned(),
                expires_at: None,
                account_email: None,
            },
        )
        .expect("construct provider"),
    );

    let (r1, r2) = tokio::join!(provider.refresh_tokens(), provider.refresh_tokens());
    let c1 = r1.expect("first refresh succeeds");
    let c2 = r2.expect("second concurrent refresh coalesces");
    assert_eq!(c1.access_token.expose(), "eyJ-single-flight-rotated");
    assert_eq!(c2.access_token.expose(), "eyJ-single-flight-rotated");
    assert_eq!(
        server.requests().len(),
        1,
        "concurrent refresh_tokens must issue only one HTTP token refresh"
    );

    let req = AiRequest::new(AiCapability::SidebarChat, vec![AiMessage::user("search")]);
    let mut stream = provider.stream(&req).await.expect("stream starts");
    let mut delta_buf = String::new();
    while let Some(ev) = stream.recv().await {
        match ev {
            AiStreamEvent::Delta(d) => delta_buf.push_str(&d),
            AiStreamEvent::Done(resp) => assert_eq!(resp.text, r#"{"q":"tax"}"#),
            AiStreamEvent::Error(e) => panic!("unexpected stream error: {e}"),
        }
    }
    assert_eq!(delta_buf, r#"{"q":"tax"}"#);
}

#[tokio::test]
async fn chatgpt_oauth_auto_refreshes_expired_token_and_persists_to_credential_store() {
    use std::sync::Mutex;

    struct RecordingStore {
        entries: Mutex<std::collections::HashMap<String, SecretString>>,
    }

    #[async_trait::async_trait]
    impl pigeon_ai::CredentialStore for RecordingStore {
        async fn resolve(&self, key: &str) -> Result<Option<SecretString>, AiError> {
            Ok(self.entries.lock().expect("lock").get(key).cloned())
        }

        async fn store(&self, key: &str, secret: SecretString) -> Result<(), AiError> {
            self.entries
                .lock()
                .expect("lock")
                .insert(key.to_owned(), secret);
            Ok(())
        }
    }

    let id_token_payload =
        URL_SAFE_NO_PAD.encode(r#"{"sub":"u1","email":"rotated@example.com"}"#.as_bytes());
    let fake_id_token = format!("eyJhbGciOiJub25lIn0.{id_token_payload}.sig");

    let server = MockHttpServer::start_with_validator(
        vec![
            MockResponse::Json {
                status: 200,
                headers: vec![],
                body: serde_json::json!({
                    "access_token": "eyJ-auto-rotated-access",
                    "refresh_token": "rt-auto-rotated-refresh",
                    "expires_in": 3600,
                    "id_token": fake_id_token
                })
                .to_string(),
            },
            sse_text_response("Refreshed OK", "gpt-5", None),
        ],
        validate_siwc_responses_request,
    )
    .await;

    let expired_creds = ChatGptOAuthCredentials {
        access_token: SecretString::new("eyJ-expired-access"),
        refresh_token: Some(SecretString::new("rt-before-refresh")),
        client_id: "oaiapp_persist_1".to_owned(),
        expires_at: Some(chrono::Utc::now() - chrono::Duration::seconds(30)),
        account_email: Some("old@example.com".to_owned()),
    };

    let mut initial_map = std::collections::HashMap::new();
    initial_map.insert(
        "chatgpt_oauth".to_owned(),
        expired_creds.to_secret_json().expect("encode"),
    );
    let store = Arc::new(RecordingStore {
        entries: Mutex::new(initial_map),
    });

    let runtime = AiRuntime::new(
        AiSettings {
            enabled: true,
            thread_summary: true,
            provider: AiProviderConfig::ChatGptOAuth {
                auth_base_url: server.base_url.clone(),
                api_base_url: format!("{}/v1", server.base_url),
                model: "gpt-5".to_owned(),
                credential_key: "chatgpt_oauth".to_owned(),
            },
            ..Default::default()
        },
        store.clone(),
    );

    let req = AiRequest::new(AiCapability::ThreadSummary, vec![AiMessage::user("hi")]);
    let resp = runtime.complete(&req).await.expect("auto refresh works");
    assert_eq!(resp.text, "Refreshed OK");

    let persisted_raw = store
        .entries
        .lock()
        .expect("lock")
        .get("chatgpt_oauth")
        .cloned()
        .expect("credential persisted");
    let persisted = ChatGptOAuthCredentials::from_secret_json(&persisted_raw).expect("decode");
    assert_eq!(persisted.access_token.expose(), "eyJ-auto-rotated-access");
    assert_eq!(
        persisted.refresh_token.as_ref().map(SecretString::expose),
        Some("rt-auto-rotated-refresh")
    );
    assert_eq!(
        persisted.account_email.as_deref(),
        Some("rotated@example.com")
    );

    let recorded = server.requests();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].target, "/api/accounts/oauth/token");
    assert_eq!(recorded[1].target, "/v1/responses");
    assert_eq!(
        recorded[1].headers.get("authorization").map(String::as_str),
        Some("Bearer eyJ-auto-rotated-access")
    );
}

#[tokio::test]
async fn runtime_concurrent_chatgpt_requests_share_single_flight_refresh_lock() {
    use std::sync::Mutex;

    struct SharedStore {
        entries: Mutex<std::collections::HashMap<String, SecretString>>,
    }

    #[async_trait::async_trait]
    impl pigeon_ai::CredentialStore for SharedStore {
        async fn resolve(&self, key: &str) -> Result<Option<SecretString>, AiError> {
            Ok(self.entries.lock().expect("lock").get(key).cloned())
        }

        async fn store(&self, key: &str, secret: SecretString) -> Result<(), AiError> {
            self.entries
                .lock()
                .expect("lock")
                .insert(key.to_owned(), secret);
            Ok(())
        }
    }

    let server = MockHttpServer::start_with_validator(
        vec![
            MockResponse::DelayedJson {
                status: 200,
                delay: Duration::from_millis(80),
                body: serde_json::json!({
                    "access_token": "eyJ-shared-lock-rotated",
                    "refresh_token": "rt-shared-lock-rotated",
                    "expires_in": 3600
                })
                .to_string(),
            },
            sse_text_response("OK-1", "gpt-5.2", None),
            sse_text_response("OK-2", "gpt-5.2", None),
        ],
        validate_siwc_responses_request,
    )
    .await;

    let expired = ChatGptOAuthCredentials {
        access_token: SecretString::new("eyJ-stale-concurrent"),
        refresh_token: Some(SecretString::new("rt-single-use")),
        client_id: "oaiapp_concurrent_1".to_owned(),
        expires_at: Some(chrono::Utc::now() - chrono::Duration::seconds(30)),
        account_email: None,
    };
    let mut map = std::collections::HashMap::new();
    map.insert(
        "chatgpt_oauth".to_owned(),
        expired.to_secret_json().expect("encode"),
    );
    let store = Arc::new(SharedStore {
        entries: Mutex::new(map),
    });

    let runtime = AiRuntime::new(
        AiSettings {
            enabled: true,
            thread_summary: true,
            provider: AiProviderConfig::ChatGptOAuth {
                auth_base_url: server.base_url.clone(),
                api_base_url: format!("{}/v1", server.base_url),
                model: "gpt-5.2".to_owned(),
                credential_key: "chatgpt_oauth".to_owned(),
            },
            ..Default::default()
        },
        store,
    );

    let req1 = AiRequest::new(AiCapability::ThreadSummary, vec![AiMessage::user("one")]);
    let req2 = AiRequest::new(AiCapability::ThreadSummary, vec![AiMessage::user("two")]);
    let (res1, res2) = tokio::join!(runtime.complete(&req1), runtime.complete(&req2));
    assert!(res1.is_ok(), "req1 failed: {res1:?}");
    assert!(res2.is_ok(), "req2 failed: {res2:?}");

    let recorded = server.requests();
    let refresh_calls = recorded
        .iter()
        .filter(|r| r.target == "/api/accounts/oauth/token")
        .count();
    assert_eq!(
        refresh_calls, 1,
        "two concurrent runtime requests must redeem refresh_token only once"
    );
}

#[tokio::test]
async fn siwc_loopback_ignores_idle_preconnect_favicon_and_stateless_error_before_valid_callback() {
    let token_server = MockHttpServer::start(vec![MockResponse::Json {
        status: 200,
        headers: vec![],
        body: serde_json::json!({
            "access_token": "eyJ-resilient-access",
            "refresh_token": "rt-resilient-refresh",
            "expires_in": 3600
        })
        .to_string(),
    }])
    .await;

    let mut cfg = SiwcAuthConfig::new("urn:uuid:22222222-3333-4444-5555-666666666666");
    cfg.auth_base_url = token_server.base_url.clone();
    cfg.api_base_url = format!("{}/v1", token_server.base_url);

    let flow = SiwcAuthFlow::start(cfg).await.expect("start flow");
    let redirect_uri = flow.redirect_uri().to_owned();
    let state = flow.state().to_owned();
    let parsed_redirect = Url::parse(&redirect_uri).expect("parse redirect");
    let addr = format!(
        "127.0.0.1:{}",
        parsed_redirect.port().expect("loopback port")
    );

    let wait_handle = tokio::spawn(flow.wait_for_callback(Duration::from_secs(5)));

    let _idle_preconnect = tokio::net::TcpStream::connect(&addr)
        .await
        .expect("open idle preconnect socket");

    let favicon_resp = reqwest::get(format!("http://{addr}/favicon.ico"))
        .await
        .expect("send favicon");
    assert_eq!(favicon_resp.status().as_u16(), 404);

    let forged_err_resp = reqwest::get(format!("{redirect_uri}?error=access_denied"))
        .await
        .expect("send error without state");
    assert_eq!(forged_err_resp.status().as_u16(), 400);

    let valid_resp = reqwest::get(format!(
        "{redirect_uri}?code=real-code&state={state}&client_id=oaiapp_resilient_1"
    ))
    .await
    .expect("send valid callback");
    assert_eq!(valid_resp.status().as_u16(), 200);

    let creds = wait_handle
        .await
        .expect("join wait")
        .expect("sign-in must still succeed after idle socket and forged error");
    assert_eq!(creds.access_token.expose(), "eyJ-resilient-access");
}

#[tokio::test]
async fn siwc_enforces_all_four_wire_invariants_across_responses_and_reauth() {
    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct StructuredTitle {
        title: String,
    }

    let server = MockHttpServer::start_with_validator(
        vec![
            MockResponse::Sse {
                status: 200,
                delay_per_chunk: Duration::ZERO,
                chunks: vec![
                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Plain \"}\n\n".to_owned(),
                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"reply\"}\n\n".to_owned(),
                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-4.1-mini\",\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":5}}}\n\n".to_owned(),
                ],
            },
            MockResponse::Sse {
                status: 200,
                delay_per_chunk: Duration::ZERO,
                chunks: vec![
                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"title\\\":\"}\n\n".to_owned(),
                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"\\\"Quarterly Sync\\\"}\"}\n\n".to_owned(),
                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-4.1-mini\",\"status\":\"completed\",\"usage\":{\"input_tokens\":14,\"output_tokens\":6}}}\n\n".to_owned(),
                ],
            },
            MockResponse::Sse {
                status: 200,
                delay_per_chunk: Duration::ZERO,
                chunks: vec![
                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Streamed\"}\n\n".to_owned(),
                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-4.1-mini\",\"status\":\"completed\"}}\n\n".to_owned(),
                ],
            },
            MockResponse::Sse {
                status: 200,
                delay_per_chunk: Duration::ZERO,
                chunks: vec![
                    "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_delta_only\",\"call_id\":\"call_delta_1\",\"name\":\"search_mail\",\"arguments\":\"\"}}\n\n".to_owned(),
                    "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_delta_only\",\"delta\":\"{\\\"query\\\":\"}\n\n".to_owned(),
                    "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_delta_only\",\"delta\":\"\\\"receipt\\\"}\"}\n\n".to_owned(),
                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-4.1-mini\",\"status\":\"completed\",\"usage\":{\"input_tokens\":20,\"output_tokens\":8}}}\n\n".to_owned(),
                ],
            },
            MockResponse::Sse {
                status: 200,
                delay_per_chunk: Duration::ZERO,
                chunks: vec![
                    "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"upstream stream failure\"}}}\n\n".to_owned(),
                ],
            },
        ],
        validate_siwc_responses_request,
    )
    .await;

    let creds = ChatGptOAuthCredentials {
        access_token: SecretString::new("eyJ-wire-check-token"),
        refresh_token: None,
        client_id: "oaiapp_wire_check_1".to_owned(),
        expires_at: None,
        account_email: None,
    };

    let provider = ChatGptOAuthProvider::new(
        server.base_url.clone(),
        format!("{}/v1", server.base_url),
        "gpt-4.1-mini",
        creds.clone(),
    )
    .expect("construct provider");

    let complete_req = AiRequest::new(
        AiCapability::ComposeAssist,
        vec![
            AiMessage {
                role: AiRole::System,
                content: "Second system instruction".to_owned(),
            },
            AiMessage::user("Say hello"),
        ],
    )
    .with_system_prompt("Top system instruction")
    .with_max_tokens(512)
    .with_temperature(0.7);
    let complete_resp = provider
        .complete(&complete_req)
        .await
        .expect("complete consumes SSE with SIWC invariants");
    assert_eq!(complete_resp.text, "Plain reply");
    assert_eq!(complete_resp.usage.input_tokens, Some(12));
    assert_eq!(complete_resp.usage.output_tokens, Some(5));

    let store = Arc::new(
        StaticCredentialStore::new()
            .with_credential("chatgpt_oauth", creds.to_secret_json().expect("encode")),
    );
    let runtime = AiRuntime::new(
        AiSettings {
            enabled: true,
            event_extraction: true,
            provider: AiProviderConfig::ChatGptOAuth {
                auth_base_url: server.base_url.clone(),
                api_base_url: format!("{}/v1", server.base_url),
                model: "gpt-4.1-mini".to_owned(),
                credential_key: "chatgpt_oauth".to_owned(),
            },
            ..Default::default()
        },
        store,
    );
    let structured_req = AiRequest::new(
        AiCapability::EventExtraction,
        vec![
            AiMessage {
                role: AiRole::System,
                content: "Return strict JSON".to_owned(),
            },
            AiMessage::user("Quarterly Sync on Monday"),
        ],
    )
    .with_system_prompt("Extract calendar event")
    .with_max_tokens(256)
    .with_temperature(0.3)
    .with_response_schema(JsonSchemaSpec::new(
        "structured_title",
        serde_json::json!({
            "type": "object",
            "properties": {"title": {"type": "string"}},
            "required": ["title"],
            "additionalProperties": false
        }),
    ));
    let structured_resp = runtime
        .complete_structured::<StructuredTitle>(&structured_req)
        .await
        .expect("structured completion consumes SSE");
    assert_eq!(
        structured_resp.value,
        StructuredTitle {
            title: "Quarterly Sync".to_owned(),
        }
    );

    let stream_req = AiRequest::new(
        AiCapability::ComposeAssist,
        vec![
            AiMessage {
                role: AiRole::System,
                content: "Stream system".to_owned(),
            },
            AiMessage::user("Go"),
        ],
    )
    .with_max_tokens(128)
    .with_temperature(0.9);
    let mut stream = provider.stream(&stream_req).await.expect("stream succeeds");
    let mut streamed_text = String::new();
    while let Some(ev) = stream.recv().await {
        match ev {
            AiStreamEvent::Delta(d) => streamed_text.push_str(&d),
            AiStreamEvent::Done(done) => assert_eq!(done.text, "Streamed"),
            AiStreamEvent::Error(e) => panic!("unexpected stream error: {e}"),
        }
    }
    assert_eq!(streamed_text, "Streamed");

    let tool_resp = provider
        .complete_tool_turn(&ProviderToolTurnRequest {
            capability: AiCapability::SidebarChat,
            system_prompt: Some("Use search_mail".to_owned()),
            messages: vec![ChatTranscriptMessage::User {
                content: "Find receipt".to_owned(),
            }],
            message_images: Default::default(),
            tools: vec![ToolDefinition {
                name: "search_mail".to_owned(),
                description: "Search mail".to_owned(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {"query": {"type": "string"}}
                }),
                safety: ToolSafety::ReadOnly,
            }],
            max_tokens: Some(400),
            temperature: Some(0.5),
            timeout_ms: Some(10_000),
        })
        .await
        .expect("tool turn assembles streamed function_call deltas");
    assert_eq!(tool_resp.tool_calls.len(), 1);
    assert_eq!(tool_resp.tool_calls[0].call_id, "call_delta_1");
    assert_eq!(tool_resp.tool_calls[0].name, "search_mail");
    assert_eq!(
        tool_resp.tool_calls[0].arguments,
        serde_json::json!({"query": "receipt"})
    );

    let failed = provider
        .complete(&AiRequest::new(
            AiCapability::ComposeAssist,
            vec![AiMessage::user("trigger failure")],
        ))
        .await
        .expect_err("response.failed must surface as ProviderHttp");
    assert!(matches!(
        failed,
        AiError::ProviderHttp {
            provider: AiProviderKind::ChatGptOAuth,
            status: 500,
            ref detail,
        } if detail.contains("upstream stream failure")
    ));

    let recorded = server.requests();
    assert_eq!(recorded.len(), 5);
    let first_body: serde_json::Value = serde_json::from_str(&recorded[0].body).expect("json");
    assert_eq!(
        first_body["instructions"],
        "Top system instruction\n\nSecond system instruction"
    );
    let first_input = first_body["input"].as_array().expect("input array");
    assert_eq!(first_input.len(), 1);
    assert_eq!(first_input[0]["role"], "user");

    for req in &recorded {
        validate_siwc_responses_request(req).expect("every /v1/responses request satisfies SIWC");
    }

    let resolved_partner = resolve_siwc_client_id_from_lookup(|key| {
        (key == SIWC_CLIENT_ID_ENV).then(|| "  oaiapp_partner_static_77  ".to_owned())
    });
    assert_eq!(
        resolved_partner.as_deref(),
        Some("oaiapp_partner_static_77")
    );
    assert_eq!(
        resolve_siwc_client_id_from_lookup(|key| {
            (key == SIWC_CLIENT_ID_ENV).then(|| "dynamic_agent_client".to_owned())
        }),
        None
    );
    assert_eq!(
        resolve_siwc_client_id_from_lookup(|key| {
            (key == SIWC_CLIENT_ID_ENV).then(|| "not_a_valid_id".to_owned())
        }),
        None
    );

    let mut partner_cfg = SiwcAuthConfig::new("urn:uuid:99999999-8888-7777-6666-555555555555");
    partner_cfg.existing_client_id = resolved_partner;
    let partner_flow = SiwcAuthFlow::start(partner_cfg)
        .await
        .expect("start partner flow");
    validate_siwc_authorize_url(partner_flow.authorize_url())
        .expect("partner oaiapp_* flow omits agent_name_hint and sends ext_agent_host_id");
    let partner_params = query_map(partner_flow.authorize_url());
    assert_eq!(
        partner_params.get("client_id").map(String::as_str),
        Some("oaiapp_partner_static_77")
    );
    assert_eq!(
        partner_params.get("ext_agent_host_id").map(String::as_str),
        Some("urn:uuid:99999999-8888-7777-6666-555555555555")
    );
    assert!(!partner_params.contains_key("agent_name_hint"));

    let initial_flow = SiwcAuthFlow::start(SiwcAuthConfig::new(
        "urn:uuid:12345678-1234-1234-1234-1234567890ab",
    ))
    .await
    .expect("start initial flow");
    validate_siwc_authorize_url(initial_flow.authorize_url())
        .expect("initial dynamic_agent_client flow sends agent_name_hint and ext_agent_host_id");
}

#[tokio::test]
async fn chatgpt_oauth_rejects_truncated_sse_and_malformed_function_call_arguments() {
    let server = MockHttpServer::start(vec![
        MockResponse::Sse {
            status: 200,
            chunks: vec![
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Partial\"}\n\n".to_owned(),
            ],
            delay_per_chunk: Duration::ZERO,
        },
        MockResponse::Sse {
            status: 200,
            chunks: vec![
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Partial\"}\n\n".to_owned(),
            ],
            delay_per_chunk: Duration::ZERO,
        },
        MockResponse::Sse {
            status: 200,
            chunks: vec![
                "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_bad_args\",\"model\":\"gpt-5\",\"status\":\"completed\",\"output\":[{\"type\":\"function_call\",\"call_id\":\"call_bad_1\",\"name\":\"search_mail\",\"arguments\":\"{\\\"query\\\":\"}]}}\n\n".to_owned(),
            ],
            delay_per_chunk: Duration::ZERO,
        },
    ])
    .await;

    let provider = ChatGptOAuthProvider::new(
        server.base_url.clone(),
        format!("{}/v1", server.base_url),
        "gpt-5",
        ChatGptOAuthCredentials {
            access_token: SecretString::new("tok_truncated_test"),
            refresh_token: None,
            client_id: "oaiapp_truncated_test".to_owned(),
            expires_at: None,
            account_email: None,
        },
    )
    .expect("build provider");

    let complete_err = provider
        .complete(&AiRequest::new(
            AiCapability::ThreadSummary,
            vec![AiMessage::user("truncated complete")],
        ))
        .await
        .expect_err("truncated SSE without response.completed must fail");
    assert!(matches!(
        complete_err,
        AiError::Transport {
            provider: AiProviderKind::ChatGptOAuth,
            ..
        }
    ));

    let mut stream = provider
        .stream(&AiRequest::new(
            AiCapability::ThreadSummary,
            vec![AiMessage::user("truncated stream")],
        ))
        .await
        .expect("stream opens");
    let mut saw_error = false;
    let mut saw_done = false;
    while let Some(ev) = stream.recv().await {
        match ev {
            AiStreamEvent::Delta(_) => {}
            AiStreamEvent::Error(AiError::Transport {
                provider: AiProviderKind::ChatGptOAuth,
                ..
            }) => saw_error = true,
            AiStreamEvent::Error(other) => panic!("unexpected error variant: {other:?}"),
            AiStreamEvent::Done(_) => saw_done = true,
        }
    }
    assert!(saw_error, "truncated stream must emit Transport error");
    assert!(!saw_done, "truncated stream must never emit Done");

    let bad_args_err = provider
        .complete_tool_turn(&ProviderToolTurnRequest {
            capability: AiCapability::SidebarChat,
            system_prompt: None,
            messages: vec![ChatTranscriptMessage::User {
                content: "trigger bad tool args".to_owned(),
            }],
            message_images: Default::default(),
            tools: vec![ToolDefinition {
                name: "search_mail".to_owned(),
                description: "Search mail".to_owned(),
                parameters: serde_json::json!({"type": "object"}),
                safety: ToolSafety::ReadOnly,
            }],
            max_tokens: None,
            temperature: None,
            timeout_ms: Some(10_000),
        })
        .await
        .expect_err("malformed function_call JSON arguments must return StructuredOutputInvalid");
    assert!(matches!(
        bad_args_err,
        AiError::StructuredOutputInvalid { .. }
    ));
}

#[tokio::test]
async fn in_flight_oauth_refresh_does_not_persist_after_runtime_disable_or_sign_out() {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use pigeon_ai::CredentialStore;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    struct RecordingStore {
        entries: Mutex<std::collections::HashMap<String, SecretString>>,
        store_calls: Mutex<usize>,
    }

    #[async_trait]
    impl CredentialStore for RecordingStore {
        async fn resolve(&self, key: &str) -> Result<Option<SecretString>, AiError> {
            Ok(self.entries.lock().expect("lock").get(key).cloned())
        }

        async fn store(&self, key: &str, secret: SecretString) -> Result<(), AiError> {
            *self.store_calls.lock().expect("lock") += 1;
            self.entries
                .lock()
                .expect("lock")
                .insert(key.to_owned(), secret);
            Ok(())
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let request_arrived = Arc::new(Notify::new());
    let release_response = Arc::new(Notify::new());
    let arrived_srv = Arc::clone(&request_arrived);
    let release_srv = Arc::clone(&release_response);

    let server_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf).await;
        arrived_srv.notify_one();
        release_srv.notified().await;
        let body = r#"{"access_token":"fresh-leaked-access-token","refresh_token":"fresh-leaked-refresh-token","expires_in":3600}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    });

    let expired_creds = ChatGptOAuthCredentials {
        access_token: SecretString::new("expired-access"),
        refresh_token: Some(SecretString::new("old-refresh")),
        client_id: "oaiapp_testclient123".to_owned(),
        expires_at: Some(chrono::Utc::now() - chrono::Duration::minutes(5)),
        account_email: Some("user@example.com".to_owned()),
    };
    let mut initial_map = std::collections::HashMap::new();
    initial_map.insert(
        "chatgpt_oauth".to_owned(),
        expired_creds.to_secret_json().expect("encode"),
    );
    let store = Arc::new(RecordingStore {
        entries: Mutex::new(initial_map),
        store_calls: Mutex::new(0),
    });

    let base_url = format!("http://{addr}");
    let mut settings = AiSettings {
        enabled: true,
        provider: AiProviderConfig::ChatGptOAuth {
            auth_base_url: base_url.clone(),
            api_base_url: base_url,
            model: "gpt-5.4-mini".to_owned(),
            credential_key: "chatgpt_oauth".to_owned(),
        },
        ..AiSettings::default()
    };
    let runtime = Arc::new(AiRuntime::new(settings.clone(), store.clone()));

    let runtime_req = Arc::clone(&runtime);
    let req_handle = tokio::spawn(async move {
        runtime_req
            .complete(&AiRequest::new(
                AiCapability::ThreadSummary,
                vec![AiMessage::user("hello")],
            ))
            .await
    });

    // Deterministically wait until the OAuth refresh HTTP request is in flight, then disable & wipe.
    request_arrived.notified().await;
    settings.enabled = false;
    runtime.update_settings(settings);
    store.entries.lock().expect("lock").clear();
    release_response.notify_one();

    let result = req_handle.await.expect("join");
    let _ = server_task.await;
    assert!(
        matches!(result, Err(AiError::Cancelled)),
        "in-flight refresh completing after disable/reset must return Cancelled, got {result:?}"
    );
    assert_eq!(
        *store.store_calls.lock().expect("lock"),
        0,
        "refreshed token must never be persisted after runtime auth epoch changed"
    );
    assert!(
        store.entries.lock().expect("lock").is_empty(),
        "credential store must stay wiped"
    );
}

#[tokio::test]
async fn chatgpt_oauth_list_models_filters_non_chat_models_and_deduplicates_without_static_fallback()
 {
    let server = MockHttpServer::start(vec![
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: serde_json::json!({
                "data": [
                    {"id": "gpt-5.2", "visibility": "list", "owned_by": "openai"},
                    {"id": "gpt-5.2", "visibility": "list", "owned_by": "openai"},
                    {"id": "gpt-5-hidden", "visibility": "hide", "owned_by": "openai"},
                    {"id": "text-embedding-3-large", "owned_by": "openai"},
                    {"id": "whisper-1", "owned_by": "openai"},
                    {"id": "tts-1-hd", "owned_by": "openai"},
                    {"id": "dall-e-3", "owned_by": "openai"},
                    {"id": "gpt-image-1", "owned_by": "openai"},
                    {"id": "omni-moderation-latest", "owned_by": "openai"},
                    {"id": "sora-2", "owned_by": "openai"},
                    {"id": "gpt-4o-realtime-preview", "owned_by": "openai"},
                    {"id": "o4-mini", "owned_by": "openai"}
                ]
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: serde_json::json!({"data": []}).to_string(),
        },
    ])
    .await;

    let creds = ChatGptOAuthCredentials {
        access_token: SecretString::new("eyJ-access"),
        refresh_token: None,
        client_id: "oaiapp_pigeon_models".to_owned(),
        expires_at: None,
        account_email: None,
    };
    let provider = ChatGptOAuthProvider::new(
        server.base_url.clone(),
        format!("{}/v1", server.base_url),
        "gpt-5.2",
        creds,
    )
    .expect("construct provider");

    let models = provider.list_models().await.expect("list models");
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["gpt-5.2", "o4-mini"]);

    let empty = provider
        .list_models()
        .await
        .expect("empty response stays empty without static fallback");
    assert!(empty.is_empty());
}

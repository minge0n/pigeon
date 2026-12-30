mod common;

#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::{MockHttpServer, MockResponse};
use pigeon_ai::{
    AiChatSession, AiError, AiProviderConfig, AiRuntime, AiSettings, ChatTurnConfig, ChatTurnEvent,
    NoCredentials, PendingChatAction, PigeonReadToolCall, PigeonToolCatalog, PigeonToolExecutor,
    PigeonToolId, StaticCredentialStore, ToolSafety, TriageAction,
};
use serde_json::json;
#[cfg(unix)]
use tempfile::TempDir;
use tokio::sync::mpsc;

struct RecordingExecutor {
    calls: Mutex<Vec<PigeonReadToolCall>>,
    call_count: AtomicUsize,
}

impl RecordingExecutor {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            call_count: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> Vec<PigeonReadToolCall> {
        self.calls.lock().expect("lock calls").clone()
    }

    fn count(&self) -> usize {
        self.call_count.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl PigeonToolExecutor for RecordingExecutor {
    async fn execute_read_tool(
        &self,
        call: PigeonReadToolCall,
    ) -> Result<serde_json::Value, String> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        self.calls.lock().expect("lock calls").push(call.clone());
        match call {
            PigeonReadToolCall::SearchMail { query, .. } => Ok(json!({
                "threads": [{
                    "thread_id": "thr-42",
                    "subject": format!("Result for {}", query.unwrap_or_default())
                }]
            })),
            PigeonReadToolCall::ReadThread { thread_id, .. } => Ok(json!({
                "thread_id": thread_id,
                "messages": [{
                    "message_id": "msg-99",
                    "from": "alice@example.com",
                    "body": "Let's meet Friday at 2pm to finalize Q3."
                }]
            })),
            PigeonReadToolCall::GetWorkspaceContext => Ok(json!({
                "active_thread_id": "thr-42"
            })),
            _ => Ok(json!({"ok": true})),
        }
    }
}

#[test]
fn tool_catalog_declares_all_14_pigeon_tools_with_expected_safety_levels() {
    let defs = PigeonToolCatalog::definitions();
    assert_eq!(defs.len(), 14);

    let read_only: Vec<&str> = defs
        .iter()
        .filter(|d| d.safety == ToolSafety::ReadOnly)
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(
        read_only,
        vec![
            "get_workspace_context",
            "search_mail",
            "read_thread",
            "list_thread_attachments",
            "read_attachment",
            "list_calendars",
            "list_calendar_events",
            "find_free_slots",
            "search_contacts",
            "list_folders",
        ]
    );

    let requires_confirm: Vec<&str> = defs
        .iter()
        .filter(|d| d.safety == ToolSafety::RequiresConfirmation)
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(
        requires_confirm,
        vec![
            "draft_email",
            "draft_reply",
            "propose_calendar_event",
            "triage_threads",
        ]
    );

    for def in &defs {
        assert!(
            def.name == pigeon_ai::READ_ATTACHMENT_TOOL_NAME
                || PigeonToolId::from_name(&def.name).is_some(),
            "unexpected tool name: {}",
            def.name
        );
        assert_eq!(def.parameters["type"], "object");
    }

    let parsed = pigeon_ai::parse_pigeon_tool_call(&pigeon_ai::ToolCallRequest {
        call_id: "c-att".to_owned(),
        name: "read_attachment".to_owned(),
        arguments: json!({
            "thread_id": "thr-1",
            "attachment_id": "att-1",
            "offset_chars": 100,
            "max_chars": 4000
        }),
        thought_signature: None,
    })
    .expect("parse read_attachment");
    assert_eq!(
        parsed,
        pigeon_ai::PigeonToolCall::Read(PigeonReadToolCall::ReadAttachment {
            thread_id: "thr-1".to_owned(),
            attachment_id: Some("att-1".to_owned()),
            filename: None,
            offset_chars: Some(100),
            max_chars: Some(4000),
        })
    );

    assert!(
        pigeon_ai::parse_pigeon_tool_call(&pigeon_ai::ToolCallRequest {
            call_id: "c-bad".to_owned(),
            name: "read_attachment".to_owned(),
            arguments: json!({ "thread_id": "thr-1" }),
            thought_signature: None,
        })
        .is_err(),
        "must require attachment_id or filename"
    );
    assert!(
        pigeon_ai::parse_pigeon_tool_call(&pigeon_ai::ToolCallRequest {
            call_id: "c-zero".to_owned(),
            name: "read_attachment".to_owned(),
            arguments: json!({ "thread_id": "thr-1", "filename": "a.txt", "max_chars": 0 }),
            thought_signature: None,
        })
        .is_err(),
        "must reject max_chars == 0"
    );
}

#[tokio::test]
async fn sidebar_chat_kill_switch_blocks_disabled_master_or_sub_toggle_with_zero_side_effects() {
    let server = MockHttpServer::start(vec![]).await;
    let executor = Arc::new(RecordingExecutor::new());

    let master_off = AiSettings {
        enabled: false,
        sidebar_chat: true,
        provider: AiProviderConfig::OpenAiCompatible {
            base_url: format!("{}/v1", server.base_url),
            model: "gpt-4.1-mini".to_owned(),
            credential_key: None,
            requires_api_key: false,
        },
        ..Default::default()
    };
    let runtime = AiRuntime::new(master_off, Arc::new(NoCredentials));
    let mut session = AiChatSession::new();
    assert!(matches!(
        runtime
            .run_chat_turn(&mut session, "find invoices", executor.clone(), None)
            .await,
        Err(AiError::Disabled)
    ));
    assert!(server.requests().is_empty());
    assert_eq!(executor.count(), 0);
    assert!(session.messages().is_empty());

    let sidebar_off = AiSettings {
        enabled: true,
        sidebar_chat: false,
        provider: AiProviderConfig::OpenAiCompatible {
            base_url: format!("{}/v1", server.base_url),
            model: "gpt-4.1-mini".to_owned(),
            credential_key: None,
            requires_api_key: false,
        },
        ..Default::default()
    };
    runtime.update_settings(sidebar_off);
    assert!(matches!(
        runtime
            .run_chat_turn(&mut session, "find invoices", executor.clone(), None)
            .await,
        Err(AiError::Disabled)
    ));
    assert!(server.requests().is_empty());
    assert_eq!(executor.count(), 0);
    assert!(session.messages().is_empty());

    #[cfg(unix)]
    {
        let dir = TempDir::new().expect("tempdir");
        let marker = dir.path().join("cli_invoked.marker");
        let script = write_mock_script(
            dir.path(),
            "mock-agy-disabled",
            &format!("touch \"{}\"\nexit 0", marker.display()),
        );
        runtime.update_settings(AiSettings {
            enabled: true,
            sidebar_chat: false,
            provider: AiProviderConfig::AgyCli {
                binary_path: Some(script),
                model: None,
                effort: None,
                timeout_secs: 5,
            },
            ..Default::default()
        });
        assert!(matches!(
            runtime
                .run_chat_turn(&mut session, "find invoices", executor.clone(), None)
                .await,
            Err(AiError::Disabled)
        ));
        assert!(
            !marker.exists(),
            "disabled sidebar_chat must never spawn CLI"
        );
        assert_eq!(executor.count(), 0);
    }
}

#[tokio::test]
async fn multi_step_read_tool_loop_and_confirmation_interception_on_openai_compatible() {
    let server = MockHttpServer::start(vec![
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "model": "gpt-4.1-mini",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": "search_mail",
                                "arguments": "{\"query\":\"Q3\",\"limit\":5}"
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": {"prompt_tokens": 20, "completion_tokens": 8}
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "model": "gpt-4.1-mini",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_2",
                            "type": "function",
                            "function": {
                                "name": "read_thread",
                                "arguments": "{\"thread_id\":\"thr-42\"}"
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": {"prompt_tokens": 35, "completion_tokens": 9}
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "model": "gpt-4.1-mini",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [
                            {
                                "id": "call_3",
                                "type": "function",
                                "function": {
                                    "name": "draft_reply",
                                    "arguments": "{\"thread_id\":\"thr-42\",\"message_id\":\"msg-99\",\"reply_all\":false,\"body_text\":\"Friday 2pm works!\"}"
                                }
                            },
                            {
                                "id": "call_4",
                                "type": "function",
                                "function": {
                                    "name": "propose_calendar_event",
                                    "arguments": "{\"title\":\"Q3 Review\",\"start_iso\":\"2026-06-12T14:00:00Z\",\"end_iso\":\"2026-06-12T15:00:00Z\",\"all_day\":false,\"guests\":[\"alice@example.com\"]}"
                                }
                            },
                            {
                                "id": "call_5",
                                "type": "function",
                                "function": {
                                    "name": "triage_threads",
                                    "arguments": "{\"thread_ids\":[\"thr-42\"],\"action\":{\"type\":\"snooze_until\",\"until_iso\":\"2026-06-12T09:00:00Z\"}}"
                                }
                            },
                            {
                                "id": "call_6",
                                "type": "function",
                                "function": {
                                    "name": "draft_email",
                                    "arguments": "{\"to\":[\"bob@example.com\"],\"subject\":\"Q3 Followup\",\"body_text\":\"Looping you in.\"}"
                                }
                            }
                        ]
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": {"prompt_tokens": 50, "completion_tokens": 22}
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "model": "gpt-4.1-mini",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "I drafted your reply, prepared a Q3 Review invite, and queued a snooze for confirmation."
                    },
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 60, "completion_tokens": 18}
            })
            .to_string(),
        },
    ])
    .await;

    let settings = AiSettings {
        enabled: true,
        sidebar_chat: true,
        provider: AiProviderConfig::OpenAiCompatible {
            base_url: format!("{}/v1", server.base_url),
            model: "gpt-4.1-mini".to_owned(),
            credential_key: None,
            requires_api_key: false,
        },
        ..Default::default()
    };
    let runtime = AiRuntime::new(settings, Arc::new(NoCredentials));
    let executor = Arc::new(RecordingExecutor::new());
    let mut session = AiChatSession::new();

    let (tx, mut rx) = mpsc::channel(32);
    let outcome = runtime
        .run_chat_turn(
            &mut session,
            "Find Alice's Q3 email, draft a reply, propose a meeting, and snooze it",
            executor.clone(),
            Some(tx),
        )
        .await
        .expect("chat turn succeeds");

    assert_eq!(outcome.tool_rounds_used, 3);
    assert!(!outcome.hit_max_tool_rounds);
    assert!(outcome.assistant_text.contains("drafted your reply"));
    assert_eq!(outcome.usage.input_tokens, Some(165));
    assert_eq!(outcome.usage.output_tokens, Some(57));

    // Only the 2 read-only tools ran against the executor; the 3 action tools were intercepted.
    assert_eq!(executor.count(), 2);
    let executed = executor.calls();
    assert!(matches!(executed[0], PigeonReadToolCall::SearchMail { .. }));
    assert!(matches!(executed[1], PigeonReadToolCall::ReadThread { .. }));

    assert_eq!(outcome.pending_actions.len(), 4);
    assert!(matches!(
        &outcome.pending_actions[0],
        PendingChatAction::OpenReplyDraft { thread_id, reply_all: false, .. } if thread_id == "thr-42"
    ));
    assert!(matches!(
        &outcome.pending_actions[1],
        PendingChatAction::ProposeCalendarEvent { title, .. } if title == "Q3 Review"
    ));
    assert!(matches!(
        &outcome.pending_actions[2],
        PendingChatAction::ConfirmThreadTriage {
            thread_ids,
            action: TriageAction::SnoozeUntil { until_iso },
        } if thread_ids == &vec!["thr-42".to_owned()] && until_iso == "2026-06-12T09:00:00Z"
    ));
    assert!(matches!(
        &outcome.pending_actions[3],
        PendingChatAction::OpenComposeDraft { subject, to, .. }
            if subject == "Q3 Followup" && to == &vec!["bob@example.com".to_owned()]
    ));

    let mut started = 0usize;
    let mut finished = 0usize;
    let mut proposed = 0usize;
    let mut saw_completed = false;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            ChatTurnEvent::ToolCallStarted { .. } => started += 1,
            ChatTurnEvent::ToolCallFinished { .. } => finished += 1,
            ChatTurnEvent::ActionProposed(_) => proposed += 1,
            ChatTurnEvent::Completed(_) => saw_completed = true,
            ChatTurnEvent::AssistantTextDelta(_) => {}
        }
    }
    assert_eq!(started, 6);
    assert_eq!(finished, 6);
    assert_eq!(proposed, 4);
    assert!(saw_completed);
}

#[tokio::test]
async fn native_tool_calling_works_on_anthropic_and_gemini_providers() {
    let anthropic_server = MockHttpServer::start(vec![
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "model": "claude-sonnet-4-5",
                "stop_reason": "tool_use",
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_1",
                    "name": "get_workspace_context",
                    "input": {}
                }],
                "usage": {"input_tokens": 12, "output_tokens": 5}
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "model": "claude-sonnet-4-5",
                "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "You are viewing thread thr-42."}],
                "usage": {"input_tokens": 18, "output_tokens": 7}
            })
            .to_string(),
        },
    ])
    .await;

    let anth_creds = Arc::new(StaticCredentialStore::new().with_credential("anthropic", "sk-ant"));
    let anth_runtime = AiRuntime::new(
        AiSettings {
            enabled: true,
            sidebar_chat: true,
            provider: AiProviderConfig::Anthropic {
                base_url: anthropic_server.base_url.clone(),
                model: "claude-sonnet-4-5".to_owned(),
                credential_key: "anthropic".to_owned(),
            },
            ..Default::default()
        },
        anth_creds,
    );
    let anth_exec = Arc::new(RecordingExecutor::new());
    let mut anth_session = AiChatSession::new();
    let anth_out = anth_runtime
        .run_chat_turn(
            &mut anth_session,
            "What am I looking at?",
            anth_exec.clone(),
            None,
        )
        .await
        .expect("anthropic tool loop succeeds");
    assert_eq!(anth_out.assistant_text, "You are viewing thread thr-42.");
    assert_eq!(anth_exec.count(), 1);
    let anth_reqs = anthropic_server.requests();
    let req2: serde_json::Value = serde_json::from_str(&anth_reqs[1].body).expect("json");
    assert_eq!(req2["messages"][2]["content"][0]["type"], "tool_result");
    assert_eq!(req2["messages"][2]["content"][0]["tool_use_id"], "toolu_1");

    let gemini_server = MockHttpServer::start(vec![
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{
                            "functionCall": {
                                "name": "search_mail",
                                "args": {"query": "receipt"}
                            }
                        }]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {"promptTokenCount": 14, "candidatesTokenCount": 6}
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{"text": "Found receipt thread thr-42."}]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {"promptTokenCount": 22, "candidatesTokenCount": 8}
            })
            .to_string(),
        },
    ])
    .await;

    let gem_creds = Arc::new(StaticCredentialStore::new().with_credential("gemini", "AIza-test"));
    let gem_runtime = AiRuntime::new(
        AiSettings {
            enabled: true,
            sidebar_chat: true,
            provider: AiProviderConfig::Gemini {
                base_url: format!("{}/v1beta", gemini_server.base_url),
                model: "gemini-2.5-flash".to_owned(),
                credential_key: "gemini".to_owned(),
            },
            ..Default::default()
        },
        gem_creds,
    );
    let gem_exec = Arc::new(RecordingExecutor::new());
    let mut gem_session = AiChatSession::new();
    let gem_out = gem_runtime
        .run_chat_turn(&mut gem_session, "Find my receipt", gem_exec.clone(), None)
        .await
        .expect("gemini tool loop succeeds");
    assert_eq!(gem_out.assistant_text, "Found receipt thread thr-42.");
    assert_eq!(gem_exec.count(), 1);
    let gem_reqs = gemini_server.requests();
    let gem_req1: serde_json::Value = serde_json::from_str(&gem_reqs[0].body).expect("json");
    assert!(gem_req1["tools"][0]["functionDeclarations"].is_array());
    let gem_req2: serde_json::Value = serde_json::from_str(&gem_reqs[1].body).expect("json");
    assert_eq!(
        gem_req2["contents"][2]["parts"][0]["functionResponse"]["name"],
        "search_mail"
    );
}

#[cfg(unix)]
fn write_mock_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join(name);
    let script = format!("#!/bin/sh\nset -eu\n{body}\n");
    std::fs::write(&path, script).expect("write script");
    let mut perms = std::fs::metadata(&path).expect("metadata").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).expect("chmod +x");
    path
}

#[cfg(unix)]
#[tokio::test]
async fn sandboxed_react_tool_envelope_works_on_claude_cli_and_agy_cli_with_locked_down_flags() {
    let dir = TempDir::new().expect("tempdir");

    for (label, use_agy) in [("claude", false), ("agy", true)] {
        let count_file = dir.path().join(format!("{label}_turn.count"));
        let args_file = dir.path().join(format!("{label}_args.log"));
        let script = write_mock_script(
            dir.path(),
            &format!("mock-{label}-react"),
            &format!(
                r#"
for a in "$@"; do
    printf '%s\n' "$a" >> "{args}"
done
cat >/dev/null
if [ ! -f "{count}" ]; then
    echo 1 > "{count}"
    printf '%s\n' '{{"type":"result","is_error":false,"structured_output":{{"step_type":"call_tools","assistant_text":"","tool_calls":[{{"call_id":"cli_call_1","name":"search_mail","arguments":{{"query":"travel"}}}}]}}}}'
else
    printf '%s\n' '{{"type":"result","is_error":false,"structured_output":{{"step_type":"respond","assistant_text":"Found travel thread thr-42 via CLI.","tool_calls":[]}}}}'
fi
"#,
                args = args_file.display(),
                count = count_file.display(),
            ),
        );

        let provider = if use_agy {
            AiProviderConfig::AgyCli {
                binary_path: Some(script),
                model: Some("gemini-4-neon".to_owned()),
                effort: None,
                timeout_secs: 15,
            }
        } else {
            AiProviderConfig::ClaudeAgentCli {
                binary_path: Some(script),
                model: Some("claude-sonnet-4-5".to_owned()),
                timeout_secs: 15,
            }
        };

        let runtime = AiRuntime::new(
            AiSettings {
                enabled: true,
                sidebar_chat: true,
                provider,
                ..Default::default()
            },
            Arc::new(NoCredentials),
        );
        let executor = Arc::new(RecordingExecutor::new());
        let mut session = AiChatSession::new();
        let outcome = runtime
            .run_chat_turn(&mut session, "Find travel emails", executor.clone(), None)
            .await
            .expect("CLI ReAct tool loop succeeds");

        assert_eq!(
            outcome.assistant_text,
            "Found travel thread thr-42 via CLI."
        );
        assert_eq!(outcome.tool_rounds_used, 1);
        assert_eq!(executor.count(), 1);

        let args_text = std::fs::read_to_string(&args_file).expect("read args");
        assert!(args_text.contains("--json-schema"));
        if use_agy {
            assert!(args_text.contains("--disable-slash-commands"));
            assert!(args_text.contains("--settings"));
        } else {
            assert!(args_text.contains("--tools"));
        }
    }
}

#[tokio::test]
async fn chat_loop_enforces_max_tool_rounds_guard() {
    let repeating_tool_response = || MockResponse::Json {
        status: 200,
        headers: vec![],
        body: json!({
            "model": "gpt-4.1-mini",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Still checking...",
                    "tool_calls": [{
                        "id": "loop_call",
                        "type": "function",
                        "function": {
                            "name": "get_workspace_context",
                            "arguments": "{}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        })
        .to_string(),
    };

    let server = MockHttpServer::start(vec![
        repeating_tool_response(),
        repeating_tool_response(),
        repeating_tool_response(),
        repeating_tool_response(),
    ])
    .await;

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
    let executor = Arc::new(RecordingExecutor::new());
    let mut session = AiChatSession::with_config(ChatTurnConfig {
        max_tool_rounds: 2,
        ..Default::default()
    });

    let outcome = runtime
        .run_chat_turn(&mut session, "loop forever", executor.clone(), None)
        .await
        .expect("bounded loop returns cleanly");

    assert!(outcome.hit_max_tool_rounds);
    assert_eq!(outcome.tool_rounds_used, 2);
    assert_eq!(executor.count(), 2);
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn chatgpt_oauth_runs_multi_turn_tool_loop_with_store_false() {
    let server = MockHttpServer::start(vec![
        MockResponse::Sse {
            status: 200,
            delay_per_chunk: std::time::Duration::ZERO,
            chunks: vec![
                "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_item_1\",\"call_id\":\"fc_1\",\"name\":\"search_mail\",\"arguments\":\"\"}}\n\n".to_owned(),
                "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_item_1\",\"delta\":\"{\\\"query\\\":\\\"contract\\\"}\"}\n\n".to_owned(),
                "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_t1\",\"model\":\"gpt-5\",\"status\":\"completed\",\"output\":[{\"type\":\"function_call\",\"call_id\":\"fc_1\",\"name\":\"search_mail\",\"arguments\":\"{\\\"query\\\":\\\"contract\\\"}\"}]}}\n\n".to_owned(),
            ],
        },
        MockResponse::Sse {
            status: 200,
            delay_per_chunk: std::time::Duration::ZERO,
            chunks: vec![
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Found contract thread thr-42.\"}\n\n".to_owned(),
                "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_t2\",\"model\":\"gpt-5\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Found contract thread thr-42.\"}]}]}}\n\n".to_owned(),
            ],
        },
    ])
    .await;

    let creds = pigeon_ai::ChatGptOAuthCredentials {
        access_token: pigeon_ai::SecretString::new("eyJ-chat-loop-token"),
        refresh_token: None,
        client_id: "oaiapp_chat_loop".to_owned(),
        expires_at: None,
        account_email: None,
    };
    let store = Arc::new(
        StaticCredentialStore::new()
            .with_credential("chatgpt_oauth", creds.to_secret_json().expect("serialize")),
    );
    let runtime = AiRuntime::new(
        AiSettings {
            enabled: true,
            sidebar_chat: true,
            provider: AiProviderConfig::ChatGptOAuth {
                auth_base_url: server.base_url.clone(),
                api_base_url: format!("{}/v1", server.base_url),
                model: "gpt-5".to_owned(),
                credential_key: "chatgpt_oauth".to_owned(),
            },
            ..Default::default()
        },
        store,
    );
    let executor = Arc::new(RecordingExecutor::new());
    let mut session = AiChatSession::new();

    let outcome = runtime
        .run_chat_turn(
            &mut session,
            "Find the contract email",
            executor.clone(),
            None,
        )
        .await
        .expect("chatgpt oauth chat loop succeeds");
    assert_eq!(outcome.assistant_text, "Found contract thread thr-42.");
    assert_eq!(outcome.tool_rounds_used, 1);
    assert_eq!(executor.count(), 1);

    let reqs = server.requests();
    assert_eq!(reqs.len(), 2);
    for req in &reqs {
        let body: serde_json::Value = serde_json::from_str(&req.body).expect("json");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert!(body.get("max_output_tokens").is_none());
        assert!(body.get("temperature").is_none());
        let inputs = body["input"].as_array().expect("input array");
        assert!(
            inputs
                .iter()
                .all(|item| item.get("role").and_then(|r| r.as_str()) != Some("system"))
        );
    }
    let second_body: serde_json::Value = serde_json::from_str(&reqs[1].body).expect("json");
    let inputs = second_body["input"].as_array().expect("input array");
    assert!(
        inputs
            .iter()
            .any(|item| item["type"] == "function_call_output" && item["call_id"] == "fc_1")
    );
}

#[tokio::test]
async fn chat_loop_caps_tool_calls_and_pending_actions_and_synthesizes_non_empty_step_limit_text() {
    let many_calls: Vec<serde_json::Value> = (1..=15)
        .map(|i| {
            json!({
                "id": format!("call_{i}"),
                "type": "function",
                "function": {
                    "name": "draft_email",
                    "arguments": format!("{{\"to\":[\"u{i}@example.com\"],\"subject\":\"S{i}\",\"body_text\":\"B{i}\"}}")
                }
            })
        })
        .collect();

    let server = MockHttpServer::start(vec![
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "model": "gpt-5.2",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": many_calls
                    },
                    "finish_reason": "tool_calls"
                }]
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "model": "gpt-5.2",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_extra",
                            "type": "function",
                            "function": {
                                "name": "get_workspace_context",
                                "arguments": "{}"
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            })
            .to_string(),
        },
    ])
    .await;

    let runtime = AiRuntime::new(
        AiSettings {
            enabled: true,
            sidebar_chat: true,
            provider: AiProviderConfig::OpenAiCompatible {
                base_url: format!("{}/v1", server.base_url),
                model: "gpt-5.2".to_owned(),
                credential_key: None,
                requires_api_key: false,
            },
            ..Default::default()
        },
        Arc::new(NoCredentials),
    );
    let executor = Arc::new(RecordingExecutor::new());
    let mut session = AiChatSession::with_config(ChatTurnConfig {
        max_tool_rounds: 1,
        ..Default::default()
    });

    let outcome = runtime
        .run_chat_turn(&mut session, "spam actions", executor, None)
        .await
        .expect("bounded turn succeeds");

    assert!(outcome.hit_max_tool_rounds);
    assert!(
        outcome.pending_actions.len() <= 8,
        "pending actions must be capped at 8, got {}",
        outcome.pending_actions.len()
    );
    assert!(
        !outcome.assistant_text.trim().is_empty(),
        "step-limit fallback must never leave empty assistant text"
    );
    let last_msg = session.messages().last().expect("last transcript message");
    assert!(
        matches!(
            last_msg,
            pigeon_ai::ChatTranscriptMessage::Assistant { text, tool_calls }
                if !text.trim().is_empty() && tool_calls.is_empty()
        ),
        "final transcript message must have non-empty assistant text: {last_msg:?}"
    );
    let tool_result_count = session
        .messages()
        .iter()
        .filter(|m| matches!(m, pigeon_ai::ChatTranscriptMessage::ToolResult(_)))
        .count();
    assert_eq!(
        tool_result_count, 12,
        "tool calls per step must be capped at 12"
    );
}

#[tokio::test]
async fn gemini_tool_loop_echoes_thought_signature_and_round_trips_persisted_session() {
    let gemini_server = MockHttpServer::start(vec![
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{
                            "functionCall": {
                                "name": "search_mail",
                                "args": {"query": "receipt"}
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
            body: json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{"text": "Found receipt thread thr-42."}]
                    },
                    "finishReason": "STOP"
                }]
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{"text": "Follow-up answered."}]
                    },
                    "finishReason": "STOP"
                }]
            })
            .to_string(),
        },
    ])
    .await;

    let creds = Arc::new(StaticCredentialStore::new().with_credential("gemini", "AIza-sig-test"));
    let runtime = AiRuntime::new(
        AiSettings {
            enabled: true,
            sidebar_chat: true,
            provider: AiProviderConfig::Gemini {
                base_url: format!("{}/v1beta", gemini_server.base_url),
                model: "gemini-3-flash-preview".to_owned(),
                credential_key: "gemini".to_owned(),
            },
            ..Default::default()
        },
        creds,
    );
    let executor = Arc::new(RecordingExecutor::new());
    let mut session = AiChatSession::new();
    let outcome = runtime
        .run_chat_turn(&mut session, "Find my receipt", executor.clone(), None)
        .await
        .expect("gemini tool loop succeeds");
    assert_eq!(outcome.assistant_text, "Found receipt thread thr-42.");

    let persisted = session.to_persisted("sess-sig", "Receipt", 100, 200);
    let encoded = serde_json::to_string(&persisted).expect("encode persisted session");
    let decoded: pigeon_ai::PersistedChatSession =
        serde_json::from_str(&encoded).expect("decode persisted session");
    assert_eq!(decoded, persisted);

    let mut restored = AiChatSession::from_persisted(decoded);
    let followup = runtime
        .run_chat_turn(&mut restored, "Any attachments?", executor, None)
        .await
        .expect("restored session turn succeeds");
    assert_eq!(followup.assistant_text, "Follow-up answered.");

    let reqs = gemini_server.requests();
    assert_eq!(reqs.len(), 3);
    let req2: serde_json::Value = serde_json::from_str(&reqs[1].body).expect("req2 json");
    assert_eq!(
        req2["contents"][1]["parts"][0]["thoughtSignature"],
        "SIG_ABC"
    );
    let req3: serde_json::Value = serde_json::from_str(&reqs[2].body).expect("req3 json");
    assert_eq!(
        req3["contents"][1]["parts"][0]["thoughtSignature"],
        "SIG_ABC"
    );
}

struct HugeThreadExecutor;

#[async_trait]
impl PigeonToolExecutor for HugeThreadExecutor {
    async fn execute_read_tool(
        &self,
        call: PigeonReadToolCall,
    ) -> Result<serde_json::Value, String> {
        match call {
            PigeonReadToolCall::ReadThread { thread_id, .. } => Ok(json!({
                "thread_id": thread_id,
                "body": "Z".repeat(75_000),
            })),
            _ => Ok(json!({"ok": true})),
        }
    }
}

#[tokio::test]
async fn oversized_thread_reads_preserve_leading_user_message_on_anthropic_wire() {
    let server = MockHttpServer::start(vec![
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "model": "claude-sonnet-5-6",
                "stop_reason": "tool_use",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "toolu_1",
                        "name": "read_thread",
                        "input": {"thread_id": "thr-1"}
                    },
                    {
                        "type": "tool_use",
                        "id": "toolu_2",
                        "name": "read_thread",
                        "input": {"thread_id": "thr-2"}
                    }
                ]
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "model": "claude-sonnet-5-6",
                "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "Compared both threads."}]
            })
            .to_string(),
        },
    ])
    .await;

    let creds = Arc::new(StaticCredentialStore::new().with_credential("anthropic", "sk-ant"));
    let runtime = AiRuntime::new(
        AiSettings {
            enabled: true,
            sidebar_chat: true,
            provider: AiProviderConfig::Anthropic {
                base_url: server.base_url.clone(),
                model: "claude-sonnet-5-6".to_owned(),
                credential_key: "anthropic".to_owned(),
            },
            ..Default::default()
        },
        creds,
    );
    let mut session = AiChatSession::new();
    let outcome = runtime
        .run_chat_turn(
            &mut session,
            "Compare thread 1 and thread 2",
            Arc::new(HugeThreadExecutor),
            None,
        )
        .await
        .expect("turn succeeds");
    assert_eq!(outcome.assistant_text, "Compared both threads.");

    let reqs = server.requests();
    assert_eq!(reqs.len(), 2);
    let req2: serde_json::Value = serde_json::from_str(&reqs[1].body).expect("req2 json");
    assert_eq!(req2["messages"][0]["role"], "user");
    assert_eq!(
        req2["messages"][0]["content"],
        "Compare thread 1 and thread 2"
    );
    assert_eq!(req2["messages"][1]["role"], "assistant");
    assert_eq!(req2["messages"][2]["role"], "user");
    assert!(
        reqs[1].body.contains("[truncated]"),
        "oversized tool results must be truncated to keep the user question"
    );
}

struct HugeMultibyteThreadExecutor;

#[async_trait]
impl PigeonToolExecutor for HugeMultibyteThreadExecutor {
    async fn execute_read_tool(
        &self,
        call: PigeonReadToolCall,
    ) -> Result<serde_json::Value, String> {
        match call {
            PigeonReadToolCall::ReadThread { thread_id, .. } => {
                let messages: Vec<_> = (1..=12)
                    .map(|i| {
                        json!({
                            "index": i,
                            "body": format!(
                                "[{thread_id}-{i}] {}",
                                "한글 보고서 검토 요청드립니다. 東京会議資料確認お願いします。🚀🎉 ".repeat(110)
                            ),
                        })
                    })
                    .collect();
                Ok(json!({
                    "thread_id": thread_id,
                    "messages": messages,
                }))
            }
            _ => Ok(json!({"ok": true})),
        }
    }
}

#[tokio::test]
async fn comparing_two_korean_threads_keeps_user_lead_and_high_byte_budget_utilization() {
    let server = MockHttpServer::start(vec![
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "model": "claude-sonnet-5-6",
                "stop_reason": "tool_use",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "toolu_ko_1",
                        "name": "read_thread",
                        "input": {"thread_id": "ko-thr-1"}
                    },
                    {
                        "type": "tool_use",
                        "id": "toolu_ko_2",
                        "name": "read_thread",
                        "input": {"thread_id": "ko-thr-2"}
                    }
                ]
            })
            .to_string(),
        },
        MockResponse::Json {
            status: 200,
            headers: vec![],
            body: json!({
                "model": "claude-sonnet-5-6",
                "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "두 한글 스레드의 핵심 차이를 정리했습니다."}]
            })
            .to_string(),
        },
    ])
    .await;

    let creds = Arc::new(StaticCredentialStore::new().with_credential("anthropic", "sk-ant"));
    let runtime = AiRuntime::new(
        AiSettings {
            enabled: true,
            sidebar_chat: true,
            provider: AiProviderConfig::Anthropic {
                base_url: server.base_url.clone(),
                model: "claude-sonnet-5-6".to_owned(),
                credential_key: "anthropic".to_owned(),
            },
            ..Default::default()
        },
        creds,
    );
    let mut session = AiChatSession::new();
    let outcome = runtime
        .run_chat_turn(
            &mut session,
            "두 12통짜리 한글 스레드를 비교해줘",
            Arc::new(HugeMultibyteThreadExecutor),
            None,
        )
        .await
        .expect("turn succeeds");
    assert_eq!(
        outcome.assistant_text,
        "두 한글 스레드의 핵심 차이를 정리했습니다."
    );

    let reqs = server.requests();
    assert_eq!(reqs.len(), 2);
    let req2: serde_json::Value = serde_json::from_str(&reqs[1].body).expect("req2 json");
    assert_eq!(req2["messages"][0]["role"], "user");
    assert_eq!(
        req2["messages"][0]["content"],
        "두 12통짜리 한글 스레드를 비교해줘"
    );

    let tool_results = req2["messages"][2]["content"]
        .as_array()
        .expect("tool result blocks");
    assert_eq!(tool_results.len(), 2);
    let min_expected_bytes = (120_000 / 2) * 85 / 100;
    for (idx, block) in tool_results.iter().enumerate() {
        let content_str = block["content"].as_str().expect("serialized tool result");
        let parsed: serde_json::Value =
            serde_json::from_str(content_str).expect("tool result json");
        assert_eq!(parsed["truncated"], json!(true));
        let preview = parsed["preview"].as_str().expect("preview string");
        assert!(preview.ends_with(" [truncated]"));
        assert!(
            content_str.len() >= min_expected_bytes,
            "Korean tool result {idx} only preserved {} bytes (expected >= {min_expected_bytes})",
            content_str.len()
        );
    }
}

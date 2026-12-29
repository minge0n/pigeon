use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::error::AiError;
use crate::json_extract::parse_structured_json;
use crate::provider::AiProvider;
use crate::settings::AiProviderKind;
use crate::types::{
    AiMessage, AiRequest, AiResponse, AiRole, AiStream, AiStreamEvent, ChatTranscriptMessage,
    JsonSchemaSpec, ProviderToolTurnRequest, ProviderToolTurnResponse, TokenUsage, ToolCallRequest,
};

pub fn resolve_binary(
    explicit_path: Option<&Path>,
    binary_label: &str,
    candidates: &[&str],
    extra_dirs: Vec<PathBuf>,
) -> Result<PathBuf, AiError> {
    if let Some(path) = explicit_path {
        if is_executable_file(path) {
            return Ok(path.to_path_buf());
        }
        return Err(AiError::CliNotFound {
            binary: path.display().to_string(),
        });
    }

    let mut search_dirs = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        search_dirs.extend(std::env::split_paths(&path_var));
    }
    search_dirs.extend(extra_dirs);

    locate_binary_in_dirs(search_dirs, candidates).ok_or_else(|| AiError::CliNotFound {
        binary: binary_label.to_owned(),
    })
}

pub fn locate_binary_in_dirs(
    dirs: impl IntoIterator<Item = PathBuf>,
    candidates: &[&str],
) -> Option<PathBuf> {
    for dir in dirs {
        for name in candidates {
            let full = dir.join(name);
            if is_executable_file(&full) {
                return Some(full);
            }
        }
    }
    None
}

pub fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn format_stdin_prompt(request: &AiRequest) -> String {
    let mut parts = Vec::new();
    if let Some(system) = &request.system_prompt
        && !system.trim().is_empty()
    {
        parts.push(format!("[System instructions]\n{}", system.trim()));
    }
    for msg in &request.messages {
        match msg.role {
            AiRole::System => parts.push(format!("[System instructions]\n{}", msg.content)),
            AiRole::User => {
                if request.messages.len() == 1 && parts.is_empty() {
                    parts.push(msg.content.clone());
                } else {
                    parts.push(format!("[User]\n{}", msg.content));
                }
            }
            AiRole::Assistant => parts.push(format!("[Assistant]\n{}", msg.content)),
        }
    }
    parts.join("\n\n")
}

pub fn prepare_sandboxed_command(binary: &Path, sandbox_dir: &Path) -> Command {
    let mut cmd = Command::new(binary);
    cmd.current_dir(sandbox_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

pub struct CliRunSpec {
    pub provider: AiProviderKind,
    pub cli_label: &'static str,
    pub default_model: String,
    pub expects_structured: bool,
}

pub async fn run_cli_complete(
    mut cmd: Command,
    sandbox_dir: TempDir,
    prompt: &str,
    timeout: Duration,
    spec: &CliRunSpec,
) -> Result<AiResponse, AiError> {
    let _sandbox_guard = sandbox_dir;
    let mut child = cmd.spawn().map_err(|err| AiError::Subprocess {
        detail: format!("failed to spawn {}: {err}", spec.cli_label),
    })?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(prompt.as_bytes())
            .await
            .map_err(|err| AiError::Subprocess {
                detail: format!("failed to write prompt to {} stdin: {err}", spec.cli_label),
            })?;
        let _ = stdin.shutdown().await;
    }

    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| AiError::Timeout {
            provider: spec.provider,
        })?
        .map_err(|err| AiError::Subprocess {
            detail: format!("failed waiting for {}: {err}", spec.cli_label),
        })?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    if !output.status.success() {
        let detail = non_empty_detail(&stderr, &stdout, output.status.code(), spec.cli_label);
        return Err(classify_cli_error(spec.provider, detail));
    }

    parse_cli_json_response(
        &stdout,
        &spec.default_model,
        spec.expects_structured,
        spec.provider,
        spec.cli_label,
    )
}

pub async fn run_cli_stream(
    mut cmd: Command,
    sandbox_dir: TempDir,
    prompt: &str,
    spec: CliRunSpec,
) -> Result<AiStream, AiError> {
    let CliRunSpec {
        provider,
        cli_label,
        default_model,
        expects_structured,
    } = spec;
    let mut child = cmd.spawn().map_err(|err| AiError::Subprocess {
        detail: format!("failed to spawn {cli_label}: {err}"),
    })?;

    let mut stdin = child.stdin.take().ok_or_else(|| AiError::Subprocess {
        detail: format!("{cli_label} stdin unavailable"),
    })?;
    let stdout = child.stdout.take().ok_or_else(|| AiError::Subprocess {
        detail: format!("{cli_label} stdout unavailable"),
    })?;
    let mut stderr = child.stderr.take();

    stdin
        .write_all(prompt.as_bytes())
        .await
        .map_err(|err| AiError::Subprocess {
            detail: format!("failed to write prompt to {cli_label} stdin: {err}"),
        })?;
    let _ = stdin.shutdown().await;
    drop(stdin);

    let (tx, rx) = mpsc::channel(32);
    let producer = tokio::spawn(async move {
        let _sandbox_guard = sandbox_dir;
        let mut lines = BufReader::new(stdout).lines();
        let mut accumulated = String::new();
        let mut usage = TokenUsage::default();
        let mut final_result_text: Option<String> = None;
        let mut saw_stream_delta = false;

        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                continue;
            };

            match val.get("type").and_then(|v| v.as_str()) {
                Some("stream_event") => {
                    if let Some(delta) = val
                        .pointer("/event/delta/text")
                        .or_else(|| val.pointer("/event/delta/partial_json"))
                        .and_then(|v| v.as_str())
                        && !delta.is_empty()
                    {
                        saw_stream_delta = true;
                        accumulated.push_str(delta);
                        if tx
                            .send(AiStreamEvent::Delta(delta.to_owned()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                Some("content_block_delta") | Some("delta") | Some("text_delta") => {
                    if let Some(delta) = val
                        .pointer("/delta/text")
                        .or_else(|| val.pointer("/delta/partial_json"))
                        .or_else(|| {
                            val.get("delta")
                                .and_then(|v| v.as_str())
                                .map(|_| &val["delta"])
                        })
                        .or_else(|| val.get("text"))
                        .and_then(|v| v.as_str())
                        && !delta.is_empty()
                    {
                        saw_stream_delta = true;
                        accumulated.push_str(delta);
                        if tx
                            .send(AiStreamEvent::Delta(delta.to_owned()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                Some("assistant") if !saw_stream_delta => {
                    if let Some(blocks) = val.pointer("/message/content").and_then(|v| v.as_array())
                    {
                        for block in blocks {
                            if let Some(text) = block.get("text").and_then(|v| v.as_str())
                                && !text.is_empty()
                            {
                                accumulated.push_str(text);
                                if tx
                                    .send(AiStreamEvent::Delta(text.to_owned()))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    }
                }
                Some("result") => {
                    if val
                        .get("is_error")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                    {
                        let detail = val
                            .get("result")
                            .or_else(|| val.get("error"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("CLI returned an error")
                            .to_owned();
                        let _ = tx
                            .send(AiStreamEvent::Error(classify_cli_error(provider, detail)))
                            .await;
                        return;
                    }
                    if let Some(u) = val.get("usage") {
                        usage.input_tokens = u.get("input_tokens").and_then(|v| v.as_u64());
                        usage.output_tokens = u.get("output_tokens").and_then(|v| v.as_u64());
                    }
                    if expects_structured
                        && let Some(structured) =
                            val.get("structured_output").filter(|v| !v.is_null())
                        && let Ok(serialized) = serde_json::to_string(structured)
                    {
                        final_result_text = Some(serialized);
                    } else if let Some(text) = val
                        .get("result")
                        .or_else(|| val.get("response"))
                        .or_else(|| val.get("text"))
                        .and_then(|v| v.as_str())
                        && !text.is_empty()
                    {
                        final_result_text = Some(text.to_owned());
                    }
                }
                _ => {}
            }
        }

        let status = child.wait().await;
        let mut stderr_buf = String::new();
        if let Some(mut err_pipe) = stderr.take() {
            let _ = err_pipe.read_to_string(&mut stderr_buf).await;
        }

        match status {
            Ok(exit) if exit.success() => {
                let text = if !accumulated.is_empty() {
                    accumulated
                } else {
                    final_result_text.unwrap_or_default()
                };
                let _ = tx
                    .send(AiStreamEvent::Done(AiResponse {
                        text,
                        model: default_model,
                        usage,
                        finish_reason: Some("stop".to_owned()),
                    }))
                    .await;
            }
            Ok(exit) => {
                let detail = non_empty_detail(&stderr_buf, "", exit.code(), cli_label);
                let _ = tx
                    .send(AiStreamEvent::Error(classify_cli_error(provider, detail)))
                    .await;
            }
            Err(err) => {
                let _ = tx
                    .send(AiStreamEvent::Error(AiError::Subprocess {
                        detail: err.to_string(),
                    }))
                    .await;
            }
        }
    });

    Ok(AiStream::from_channel(rx, Some(producer)))
}

pub fn parse_cli_json_response(
    stdout: &str,
    default_model: &str,
    expects_structured: bool,
    provider: AiProviderKind,
    cli_label: &str,
) -> Result<AiResponse, AiError> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err(AiError::Subprocess {
            detail: format!("{cli_label} returned empty output"),
        });
    }

    let envelope = extract_result_envelope(trimmed, cli_label)?;
    if envelope.is_error.unwrap_or(false) {
        let detail = envelope
            .result
            .or(envelope.response)
            .unwrap_or_else(|| format!("{cli_label} reported an error"));
        return Err(classify_cli_error(provider, detail));
    }

    let text = if expects_structured
        && let Some(structured) = envelope.structured_output.filter(|v| !v.is_null())
    {
        serde_json::to_string(&structured).map_err(|err| AiError::StructuredOutputInvalid {
            detail: err.to_string(),
            raw_output: trimmed.to_owned(),
        })?
    } else {
        envelope
            .result
            .or(envelope.response)
            .or(envelope.text)
            .unwrap_or_default()
    };

    Ok(AiResponse {
        text,
        model: envelope.model.unwrap_or_else(|| default_model.to_owned()),
        usage: TokenUsage {
            input_tokens: envelope.usage.as_ref().and_then(|u| u.input_tokens),
            output_tokens: envelope.usage.as_ref().and_then(|u| u.output_tokens),
        },
        finish_reason: envelope.subtype,
    })
}

fn extract_result_envelope(trimmed: &str, cli_label: &str) -> Result<CliResultEnvelope, AiError> {
    if let Ok(env) = serde_json::from_str::<CliResultEnvelope>(trimmed) {
        return Ok(env);
    }
    if let Ok(array) = serde_json::from_str::<Vec<serde_json::Value>>(trimmed)
        && let Some(result_val) = array
            .into_iter()
            .rev()
            .find(|v| v.get("type").and_then(|t| t.as_str()) == Some("result"))
        && let Ok(env) = serde_json::from_value::<CliResultEnvelope>(result_val)
    {
        return Ok(env);
    }
    for line in trimmed.lines().rev() {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(line.trim())
            && val.get("type").and_then(|t| t.as_str()) == Some("result")
            && let Ok(env) = serde_json::from_value::<CliResultEnvelope>(val)
        {
            return Ok(env);
        }
    }
    Err(AiError::Subprocess {
        detail: format!("failed to parse {cli_label} JSON output"),
    })
}

pub fn classify_cli_error(provider: AiProviderKind, detail: String) -> AiError {
    if looks_like_auth_failure(&detail) {
        AiError::AuthRequired { provider, detail }
    } else {
        AiError::Subprocess { detail }
    }
}

pub fn looks_like_auth_failure(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("not logged in")
        || lower.contains("auth login")
        || lower.contains("agy login")
        || lower.contains("unauthorized")
        || lower.contains("unauthenticated")
        || lower.contains("authentication")
        || lower.contains("invalid api key")
}

pub fn non_empty_detail(stderr: &str, stdout: &str, code: Option<i32>, cli_label: &str) -> String {
    let err_trimmed = stderr.trim();
    if !err_trimmed.is_empty() {
        return err_trimmed.to_owned();
    }
    let out_trimmed = stdout.trim();
    if !out_trimmed.is_empty() {
        return out_trimmed.to_owned();
    }
    match code {
        Some(c) => format!("{cli_label} exited with status {c}"),
        None => format!("{cli_label} terminated by signal"),
    }
}

#[derive(Deserialize)]
struct CliResultEnvelope {
    subtype: Option<String>,
    is_error: Option<bool>,
    result: Option<String>,
    response: Option<String>,
    text: Option<String>,
    structured_output: Option<serde_json::Value>,
    model: Option<String>,
    usage: Option<CliUsage>,
}

#[derive(Deserialize)]
struct CliUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

pub async fn complete_cli_react_tool_turn(
    provider: &dyn AiProvider,
    request: &ProviderToolTurnRequest,
) -> Result<ProviderToolTurnResponse, AiError> {
    let schema = JsonSchemaSpec::new(
        "pigeon_react_step",
        serde_json::json!({
            "type": "object",
            "properties": {
                "step_type": {
                    "type": "string",
                    "enum": ["call_tools", "respond"]
                },
                "assistant_text": { "type": "string" },
                "tool_calls": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "call_id": { "type": "string" },
                            "name": { "type": "string" },
                            "arguments": { "type": "object" }
                        },
                        "required": ["call_id", "name", "arguments"]
                    }
                }
            },
            "required": ["step_type", "assistant_text", "tool_calls"],
            "additionalProperties": false
        }),
    );

    let tools_json = serde_json::to_string_pretty(&request.tools).map_err(|err| {
        AiError::InvalidRequest(format!("failed to serialize tool definitions: {err}"))
    })?;

    let mut sys_parts = Vec::new();
    if let Some(sys) = &request.system_prompt
        && !sys.trim().is_empty()
    {
        sys_parts.push(sys.trim().to_owned());
    }
    sys_parts.push(format!(
        "You have zero shell or filesystem access. To interact with Pigeon, respond strictly with JSON matching the schema: set step_type to \"call_tools\" with tool_calls from the catalog below, or set step_type to \"respond\" with your final assistant_text and an empty tool_calls array.\n\nAvailable Pigeon tools:\n{tools_json}"
    ));

    let mut messages = Vec::new();
    for msg in &request.messages {
        match msg {
            ChatTranscriptMessage::User { content } => {
                messages.push(AiMessage::user(content.clone()));
            }
            ChatTranscriptMessage::Assistant { text, tool_calls } => {
                if tool_calls.is_empty() {
                    messages.push(AiMessage::assistant(text.clone()));
                } else {
                    let serialized = serde_json::to_string(&serde_json::json!({
                        "step_type": "call_tools",
                        "assistant_text": text,
                        "tool_calls": tool_calls,
                    }))
                    .unwrap_or_default();
                    messages.push(AiMessage::assistant(serialized));
                }
            }
            ChatTranscriptMessage::ToolResult(res) => {
                let payload = serde_json::to_string(&serde_json::json!({
                    "call_id": res.call_id,
                    "tool_name": res.tool_name,
                    "is_error": res.is_error,
                    "content": res.content,
                }))
                .unwrap_or_default();
                messages.push(AiMessage::user(format!("[Tool Result]\n{payload}")));
            }
        }
    }

    let mut ai_req = AiRequest::new(request.capability, messages)
        .with_system_prompt(sys_parts.join("\n\n"))
        .with_response_schema(schema);
    ai_req.max_tokens = request.max_tokens;
    ai_req.temperature = request.temperature;
    ai_req.timeout_ms = request.timeout_ms;

    let raw = provider.complete(&ai_req).await?;
    let envelope: ReactStepEnvelope = parse_structured_json(&raw.text)?;

    let tool_calls = if envelope.step_type == "call_tools" {
        envelope
            .tool_calls
            .into_iter()
            .enumerate()
            .map(|(idx, call)| {
                let arguments = match call.arguments {
                    serde_json::Value::String(s) => {
                        serde_json::from_str(&s).unwrap_or_else(|_| serde_json::json!({}))
                    }
                    other => other,
                };
                let call_id = if call.call_id.trim().is_empty() {
                    format!("cli_call_{}", idx + 1)
                } else {
                    call.call_id
                };
                ToolCallRequest {
                    call_id,
                    name: call.name,
                    arguments,
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    Ok(ProviderToolTurnResponse {
        text: envelope.assistant_text,
        tool_calls,
        model: raw.model,
        usage: raw.usage,
        finish_reason: raw.finish_reason,
    })
}

#[derive(Deserialize)]
struct ReactStepEnvelope {
    step_type: String,
    #[serde(default)]
    assistant_text: String,
    #[serde(default)]
    tool_calls: Vec<ReactToolCallWire>,
}

#[derive(Deserialize)]
struct ReactToolCallWire {
    #[serde(default)]
    call_id: String,
    name: String,
    #[serde(default)]
    arguments: serde_json::Value,
}

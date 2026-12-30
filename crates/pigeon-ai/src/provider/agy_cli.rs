use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::error::AiError;
use crate::image_prepare::prepare_request_images_for_provider;
use crate::provider::AiProvider;
use crate::provider::cli_common::{
    BoundedReadError, ChildTreeGuard, CliOutputResult, CliReactContentBlock, CliRunSpec,
    MAX_CLI_OUTPUT_BYTES, apply_sanitized_cli_env, build_cli_react_prompt_blocks,
    classify_cli_error, complete_cli_react_tool_turn, format_stdin_prompt, non_empty_detail,
    parse_cli_react_response, prepare_sandboxed_command, read_bounded, resolve_binary,
    run_cli_complete, run_cli_output, run_cli_stream, user_home_dir,
};
use crate::settings::{
    AgyEffort, AiProviderKind, DEFAULT_CLAUDE_CLI_TIMEOUT_SECS, known_agy_supported_efforts,
    split_agy_model_effort_suffix,
};
use crate::types::{
    AiModelInfo, AiRequest, AiResponse, AiStream, ProviderAvailability, ProviderToolTurnRequest,
    ProviderToolTurnResponse, TokenUsage,
};

pub const AGY_APP_DATA_DIR_NAME: &str = "pigeon-agy";
const AGY_UNIFIED_SESSION_MARKER: &str = "antigravity-oauth-token-unified-session";
const AGY_EPHEMERAL_SUBDIRS: [&str; 4] = ["conversations", "brain", "annotations", "log"];
const AGY_EPHEMERAL_FILES: [&str; 4] = [
    "cli.log",
    "conversation_summaries.db",
    "conversation_summaries.db-wal",
    "conversation_summaries.db-shm",
];

pub const AGY_DENY_ALL_SETTINGS: &str = r#"{"agentMode":"plan","permissions":{"deny":["*","read_file(*)","write_file(*)","edit_file(*)","command(*)","run_command(*)","mcp(*)","read_url(*)","read_url_content(*)","execute_url(*)","search_web(*)","web_search(*)","unsandboxed(*)","subagent(*)"]}}"#;

#[derive(Clone, Debug, Default)]
pub(crate) struct AgyModelCatalog {
    efforts_by_model: Arc<RwLock<HashMap<String, Option<Vec<AgyEffort>>>>>,
}

impl AgyModelCatalog {
    pub(crate) fn record(&self, discovered: HashMap<String, Option<Vec<AgyEffort>>>) {
        let mut guard = self
            .efforts_by_model
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.extend(discovered);
    }

    fn contains_exact(&self, model_id: &str) -> bool {
        self.efforts_by_model
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(model_id)
    }

    fn has_effort_variants(&self, base_model: &str) -> bool {
        self.efforts_by_model
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(base_model)
            .and_then(|v| v.as_ref())
            .is_some_and(|levels| !levels.is_empty())
    }

    fn supported_efforts(&self, base_model: &str) -> Option<Vec<AgyEffort>> {
        if let Some(Some(discovered)) = self
            .efforts_by_model
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(base_model)
        {
            return Some(discovered.clone());
        }
        known_agy_supported_efforts(base_model).map(|slice| slice.to_vec())
    }
}

#[derive(Clone, Debug)]
pub struct AgyCliProvider {
    binary_path: Option<PathBuf>,
    model: Option<String>,
    effort: Option<AgyEffort>,
    timeout_secs: u64,
    probe_timeout: Duration,
    state_dir: Option<PathBuf>,
    model_catalog: AgyModelCatalog,
}

impl AgyCliProvider {
    pub fn new(
        binary_path: Option<PathBuf>,
        model: Option<String>,
        effort: Option<AgyEffort>,
        timeout_secs: u64,
    ) -> Self {
        Self {
            binary_path,
            model,
            effort,
            timeout_secs: if timeout_secs == 0 {
                DEFAULT_CLAUDE_CLI_TIMEOUT_SECS
            } else {
                timeout_secs
            },
            probe_timeout: Duration::from_secs(10),
            state_dir: None,
            model_catalog: AgyModelCatalog::default(),
        }
    }

    pub fn with_probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = timeout.max(Duration::from_millis(1));
        self
    }

    pub fn with_state_dir(mut self, state_dir: impl Into<PathBuf>) -> Self {
        self.state_dir = Some(state_dir.into());
        self
    }

    pub(crate) fn with_model_catalog(mut self, catalog: AgyModelCatalog) -> Self {
        self.model_catalog = catalog;
        self
    }

    fn resolve_model_and_effort(&self) -> (Option<String>, Option<AgyEffort>) {
        let Some(raw_model) = self
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        else {
            return (None, self.effort);
        };

        let (base_model, requested_effort) = if self.model_catalog.contains_exact(raw_model) {
            (raw_model, self.effort)
        } else {
            let (base, suffix_effort) = split_agy_model_effort_suffix(raw_model);
            let is_effort_family = self.model_catalog.has_effort_variants(base)
                || known_agy_supported_efforts(base).is_some_and(|levels| !levels.is_empty());
            if suffix_effort.is_some() && is_effort_family {
                (base, self.effort.or(suffix_effort))
            } else {
                (raw_model, self.effort)
            }
        };

        let resolved_effort = match (
            requested_effort,
            self.model_catalog.supported_efforts(base_model),
        ) {
            (Some(req), Some(supported)) => clamp_agy_effort(req, &supported),
            (req, None) => req,
            (None, _) => None,
        };

        (Some(base_model.to_owned()), resolved_effort)
    }

    fn resolve_binary(&self) -> Result<PathBuf, AiError> {
        resolve_binary(
            self.binary_path.as_deref(),
            "agy",
            agy_binary_candidates(),
            standard_agy_dirs(),
        )
    }

    fn request_timeout(&self, request: &AiRequest) -> Duration {
        match request.timeout_ms {
            Some(ms) => Duration::from_millis(ms.max(1)),
            None => Duration::from_secs(self.timeout_secs),
        }
    }

    fn prepare_isolated_state_dir(&self) -> Result<(PathBuf, Option<TempDir>), AiError> {
        let (root, guard) = match &self.state_dir {
            Some(path) => (path.clone(), None),
            None => {
                let tmp = TempDir::new().map_err(|err| AiError::Subprocess {
                    detail: format!("failed to create isolated agy state dir: {err}"),
                })?;
                let path = tmp.path().to_path_buf();
                (path, Some(tmp))
            }
        };

        let config_dir = root.join("config");
        let app_data_dir = root.join(AGY_APP_DATA_DIR_NAME);
        fs::create_dir_all(&config_dir).map_err(|err| AiError::Subprocess {
            detail: format!("failed to create agy config dir: {err}"),
        })?;
        fs::create_dir_all(&app_data_dir).map_err(|err| AiError::Subprocess {
            detail: format!("failed to create agy app data dir: {err}"),
        })?;

        let home = user_home_dir();
        sync_unified_session_marker(home.as_deref(), &app_data_dir);

        Ok((root, guard))
    }

    fn prepare_acp_state_dir(&self) -> Result<(PathBuf, TempDir), AiError> {
        let tmp = TempDir::new().map_err(|err| AiError::Subprocess {
            detail: format!("failed to create isolated agy acp state dir: {err}"),
        })?;
        let root = tmp.path().to_path_buf();
        let config_dir = root.join("config");
        let app_data_dir = root.join(AGY_APP_DATA_DIR_NAME);
        fs::create_dir_all(&config_dir).map_err(|err| AiError::Subprocess {
            detail: format!("failed to create agy acp config dir: {err}"),
        })?;
        fs::create_dir_all(&app_data_dir).map_err(|err| AiError::Subprocess {
            detail: format!("failed to create agy acp app data dir: {err}"),
        })?;

        let home = user_home_dir();
        sync_unified_session_marker(home.as_deref(), &app_data_dir);

        fs::write(app_data_dir.join("settings.json"), AGY_DENY_ALL_SETTINGS).map_err(|err| {
            AiError::Subprocess {
                detail: format!("failed to write agy acp deny-all settings: {err}"),
            }
        })?;

        Ok((root, tmp))
    }

    fn build_command(
        &self,
        binary: &Path,
        sandbox_dir: &Path,
        state_dir: &Path,
        request: &AiRequest,
        stream: bool,
    ) -> Result<Command, AiError> {
        let mut cmd = prepare_sandboxed_command(binary, sandbox_dir);

        cmd.arg("--gemini_dir")
            .arg(state_dir)
            .arg("--app_data_dir")
            .arg(AGY_APP_DATA_DIR_NAME)
            .arg("--no-server")
            .arg("--mode")
            .arg("plan")
            .arg("--sandbox")
            .arg("--disable-slash-commands")
            .arg("--settings")
            .arg(AGY_DENY_ALL_SETTINGS)
            .arg("--input-format")
            .arg("text");

        if stream {
            cmd.arg("--output-format").arg("stream-json");
        } else {
            cmd.arg("--output-format").arg("json");
        }

        let (resolved_model, resolved_effort) = self.resolve_model_and_effort();
        if let Some(model) = resolved_model {
            cmd.arg("--model").arg(model);
        }

        if let Some(effort) = resolved_effort {
            cmd.arg("--effort").arg(effort.as_str());
        }

        if let Some(schema) = &request.response_schema {
            let schema_json = serde_json::to_string(&schema.schema).map_err(|err| {
                AiError::InvalidRequest(format!("invalid response JSON schema: {err}"))
            })?;
            cmd.arg("--json-schema").arg(schema_json);
        }

        Ok(cmd)
    }
}

#[async_trait]
impl AiProvider for AgyCliProvider {
    fn kind(&self) -> AiProviderKind {
        AiProviderKind::AgyCli
    }

    async fn complete(&self, request: &AiRequest) -> Result<AiResponse, AiError> {
        let binary = self.resolve_binary()?;
        let sandbox_dir = TempDir::new().map_err(|err| AiError::Subprocess {
            detail: format!("failed to create sandbox temp dir: {err}"),
        })?;
        let (state_dir, state_guard) = self.prepare_isolated_state_dir()?;
        let prompt = format_stdin_prompt(request);
        let timeout = self.request_timeout(request);
        let cmd = self.build_command(&binary, sandbox_dir.path(), &state_dir, request, false)?;

        let (resolved_model, _) = self.resolve_model_and_effort();
        let spec = CliRunSpec {
            provider: AiProviderKind::AgyCli,
            cli_label: "agy CLI",
            default_model: resolved_model.unwrap_or_else(|| "agy-cli".to_owned()),
            expects_structured: request.response_schema.is_some(),
        };
        run_cli_complete(cmd, sandbox_dir, state_guard, &prompt, timeout, &spec).await
    }

    async fn stream(&self, request: &AiRequest) -> Result<AiStream, AiError> {
        let binary = self.resolve_binary()?;
        let sandbox_dir = TempDir::new().map_err(|err| AiError::Subprocess {
            detail: format!("failed to create sandbox temp dir: {err}"),
        })?;
        let (state_dir, state_guard) = self.prepare_isolated_state_dir()?;
        let prompt = format_stdin_prompt(request);
        let timeout = self.request_timeout(request);
        let cmd = self.build_command(&binary, sandbox_dir.path(), &state_dir, request, true)?;
        let (resolved_model, _) = self.resolve_model_and_effort();
        let spec = CliRunSpec {
            provider: AiProviderKind::AgyCli,
            cli_label: "agy CLI",
            default_model: resolved_model.unwrap_or_else(|| "agy-cli".to_owned()),
            expects_structured: request.response_schema.is_some(),
        };

        run_cli_stream(cmd, sandbox_dir, state_guard, &prompt, timeout, spec).await
    }

    async fn probe(&self) -> Result<ProviderAvailability, AiError> {
        let binary = match self.resolve_binary() {
            Ok(path) => path,
            Err(AiError::CliNotFound { binary }) => {
                return Ok(ProviderAvailability {
                    available: false,
                    authenticated: false,
                    detail: Some(format!("binary not found: {binary}")),
                });
            }
            Err(err) => return Err(err),
        };

        let sandbox_dir = TempDir::new().map_err(|err| AiError::Subprocess {
            detail: format!("failed to create sandbox temp dir: {err}"),
        })?;
        let (state_dir, _state_guard) = self.prepare_isolated_state_dir()?;

        let mut cmd = Command::new(&binary);
        apply_sanitized_cli_env(&mut cmd);
        cmd.arg("--gemini_dir")
            .arg(&state_dir)
            .arg("--app_data_dir")
            .arg(AGY_APP_DATA_DIR_NAME)
            .args(["login", "--status"])
            .current_dir(sandbox_dir.path());

        let output = match run_cli_output(cmd, self.probe_timeout).await {
            CliOutputResult::Completed(out) => out,
            CliOutputResult::SpawnOrIo(err) => {
                return Ok(ProviderAvailability {
                    available: false,
                    authenticated: false,
                    detail: Some(err.to_string()),
                });
            }
            CliOutputResult::TimedOut => {
                return Ok(ProviderAvailability {
                    available: true,
                    authenticated: false,
                    detail: Some("agy login --status timed out".to_owned()),
                });
            }
        };

        if output.status.success() {
            return Ok(ProviderAvailability {
                available: true,
                authenticated: true,
                detail: None,
            });
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = non_empty_detail(&stderr, &stdout, output.status.code(), "agy CLI");
        Err(AiError::AuthRequired {
            provider: AiProviderKind::AgyCli,
            detail,
        })
    }

    async fn list_models(&self) -> Result<Vec<AiModelInfo>, AiError> {
        let binary = self.resolve_binary()?;
        let sandbox_dir = TempDir::new().map_err(|err| AiError::Subprocess {
            detail: format!("failed to create sandbox temp dir: {err}"),
        })?;
        let (state_dir, _state_guard) = self.prepare_isolated_state_dir()?;

        let mut cmd = Command::new(&binary);
        apply_sanitized_cli_env(&mut cmd);
        cmd.arg("--gemini_dir")
            .arg(&state_dir)
            .arg("--app_data_dir")
            .arg(AGY_APP_DATA_DIR_NAME)
            .arg("--no-server")
            .arg("models")
            .current_dir(sandbox_dir.path());

        let output = match run_cli_output(cmd, Duration::from_secs(15)).await {
            CliOutputResult::Completed(out) => out,
            CliOutputResult::TimedOut => {
                return Err(AiError::Timeout {
                    provider: AiProviderKind::AgyCli,
                });
            }
            CliOutputResult::SpawnOrIo(err) => {
                return Err(AiError::Subprocess {
                    detail: format!("failed running agy models: {err}"),
                });
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            let detail = non_empty_detail(&stderr, &stdout, output.status.code(), "agy CLI");
            return Err(crate::provider::cli_common::classify_cli_error(
                AiProviderKind::AgyCli,
                detail,
            ));
        }

        let (models, discovered_efforts) = parse_agy_models_output_with_catalog(&stdout);
        self.model_catalog.record(discovered_efforts);
        Ok(models)
    }

    async fn complete_tool_turn(
        &self,
        request: &ProviderToolTurnRequest,
    ) -> Result<ProviderToolTurnResponse, AiError> {
        if !request.has_images() {
            return complete_cli_react_tool_turn(self, request).await;
        }
        self.complete_acp_multimodal_tool_turn(request).await
    }
}

enum AcpStepError {
    Rpc(String),
    Io(String),
    Eof,
    OutputLimit,
}

impl AgyCliProvider {
    async fn complete_acp_multimodal_tool_turn(
        &self,
        request: &ProviderToolTurnRequest,
    ) -> Result<ProviderToolTurnResponse, AiError> {
        let prepared = prepare_request_images_for_provider(AiProviderKind::AgyCli, request).await?;
        let (ai_req, prompt_blocks) = build_cli_react_prompt_blocks(prepared.as_ref(), true)?;
        let binary = self.resolve_binary()?;
        let sandbox_dir = TempDir::new().map_err(|err| AiError::Subprocess {
            detail: format!("failed to create sandbox temp dir: {err}"),
        })?;
        let (state_dir, _state_guard) = self.prepare_acp_state_dir()?;
        let timeout = self.request_timeout(&ai_req);

        let mut cmd = prepare_sandboxed_command(&binary, sandbox_dir.path());
        cmd.arg("acp")
            .arg("--gemini_dir")
            .arg(&state_dir)
            .arg("--app_data_dir")
            .arg(AGY_APP_DATA_DIR_NAME)
            .arg("--sandbox")
            .arg("--include-default-customizations=false")
            .arg("--disable-telemetry");

        let mut child = cmd.spawn().map_err(|err| AiError::Subprocess {
            detail: format!("failed to spawn agy acp: {err}"),
        })?;
        let mut tree_guard = ChildTreeGuard::new(&child);

        let mut stdin = child.stdin.take().ok_or_else(|| AiError::Subprocess {
            detail: "agy acp stdin unavailable".to_owned(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| AiError::Subprocess {
            detail: "agy acp stdout unavailable".to_owned(),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| AiError::Subprocess {
            detail: "agy acp stderr unavailable".to_owned(),
        })?;

        let stderr_task =
            tokio::spawn(async move { read_bounded(stderr, MAX_CLI_OUTPUT_BYTES).await });

        let (resolved_model, resolved_effort) = self.resolve_model_and_effort();
        let cwd_str = sandbox_dir.path().to_string_lossy().into_owned();
        let acp_blocks: Vec<serde_json::Value> = prompt_blocks
            .into_iter()
            .map(|block| match block {
                CliReactContentBlock::Text(text) => serde_json::json!({
                    "type": "text",
                    "text": text,
                }),
                CliReactContentBlock::Image(img) => serde_json::json!({
                    "type": "image",
                    "data": img.data_base64,
                    "mimeType": img.media_type,
                }),
            })
            .collect();

        let protocol_fut = async {
            let mut reader = BoundedAcpReader::new(stdout, MAX_CLI_OUTPUT_BYTES);
            let mut ignored_text = String::new();

            send_acp_json(
                &mut stdin,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": 1,
                        "clientCapabilities": {}
                    }
                }),
            )
            .await?;
            let _ = read_acp_response(&mut reader, &mut stdin, 1, &mut ignored_text).await?;

            send_acp_json(
                &mut stdin,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "session/new",
                    "params": {
                        "cwd": cwd_str,
                        "mcpServers": []
                    }
                }),
            )
            .await?;
            let new_res = read_acp_response(&mut reader, &mut stdin, 2, &mut ignored_text).await?;

            let session_id = new_res
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AcpStepError::Io("agy acp session/new omitted sessionId".to_owned())
                })?
                .to_owned();

            if acp_advertises_plan_mode(&new_res)
                && new_res
                    .pointer("/modes/currentModeId")
                    .and_then(|v| v.as_str())
                    != Some("plan")
            {
                send_acp_json(
                    &mut stdin,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 5,
                        "method": "session/set_mode",
                        "params": {
                            "sessionId": session_id,
                            "modeId": "plan",
                        }
                    }),
                )
                .await?;
                let _ = read_acp_response(&mut reader, &mut stdin, 5, &mut ignored_text).await?;
            }

            let (available_models, current_model_id) = extract_acp_models(&new_res);
            let chosen_model_id = resolve_acp_model_id(
                resolved_model.as_deref(),
                resolved_effort,
                &available_models,
                current_model_id.as_deref(),
            );
            if let Some(model_id) = &chosen_model_id {
                send_acp_json(
                    &mut stdin,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "session/set_model",
                        "params": {
                            "sessionId": session_id,
                            "modelId": model_id,
                        }
                    }),
                )
                .await?;
                let _ = read_acp_response(&mut reader, &mut stdin, 3, &mut ignored_text).await?;
            }

            let mut accumulated_text = String::new();
            send_acp_json(
                &mut stdin,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "session/prompt",
                    "params": {
                        "sessionId": session_id,
                        "prompt": acp_blocks,
                    }
                }),
            )
            .await?;
            let prompt_res =
                read_acp_response(&mut reader, &mut stdin, 4, &mut accumulated_text).await?;

            if accumulated_text.trim().is_empty()
                && let Some(fallback) = prompt_res
                    .get("text")
                    .or_else(|| prompt_res.pointer("/content/text"))
                    .and_then(|v| v.as_str())
            {
                accumulated_text.push_str(fallback);
            }

            let usage = extract_acp_usage(&prompt_res);
            let model_label = chosen_model_id
                .or(current_model_id)
                .or(resolved_model)
                .unwrap_or_else(|| "agy-cli".to_owned());

            Ok::<(String, String, TokenUsage), AcpStepError>((accumulated_text, model_label, usage))
        };

        let outcome = tokio::time::timeout(timeout, protocol_fut).await;
        drop(stdin);
        tree_guard.terminate_and_reap(&mut child).await;

        let stderr_text = match tokio::time::timeout(Duration::from_millis(500), stderr_task).await
        {
            Ok(Ok(Ok(bytes))) => String::from_utf8_lossy(&bytes).into_owned(),
            Ok(Ok(Err(BoundedReadError::LimitExceeded))) => {
                "agy acp stderr exceeded output limit".to_owned()
            }
            _ => String::new(),
        };

        let (accumulated_text, model_label, usage) = match outcome {
            Ok(Ok(result)) => result,
            Ok(Err(AcpStepError::Rpc(detail))) => {
                return Err(classify_cli_error(AiProviderKind::AgyCli, detail));
            }
            Ok(Err(AcpStepError::OutputLimit)) => {
                return Err(AiError::Subprocess {
                    detail: format!("agy acp stdout exceeded {MAX_CLI_OUTPUT_BYTES} bytes limit"),
                });
            }
            Ok(Err(AcpStepError::Eof)) => {
                let detail = non_empty_detail(&stderr_text, "", None, "agy acp");
                return Err(classify_cli_error(AiProviderKind::AgyCli, detail));
            }
            Ok(Err(AcpStepError::Io(detail))) => {
                let combined = if stderr_text.trim().is_empty() {
                    detail
                } else {
                    format!("{detail}: {}", stderr_text.trim())
                };
                return Err(classify_cli_error(AiProviderKind::AgyCli, combined));
            }
            Err(_) => {
                return Err(AiError::Timeout {
                    provider: AiProviderKind::AgyCli,
                });
            }
        };

        let raw = AiResponse {
            text: accumulated_text.clone(),
            model: model_label.clone(),
            usage,
            finish_reason: Some("stop".to_owned()),
        };

        match parse_cli_react_response(raw) {
            Ok(parsed) => Ok(parsed),
            Err(AiError::StructuredOutputInvalid { .. }) => {
                let trimmed = accumulated_text.trim();
                if !trimmed.is_empty()
                    && !trimmed.contains("\"call_tools\"")
                    && !trimmed.contains("\"tool_calls\"")
                {
                    Ok(ProviderToolTurnResponse {
                        text: trimmed.to_owned(),
                        tool_calls: Vec::new(),
                        model: model_label,
                        usage,
                        finish_reason: Some("stop".to_owned()),
                    })
                } else {
                    Err(AiError::StructuredOutputInvalid {
                        detail: "agy acp returned invalid tool-turn JSON".to_owned(),
                        raw_output: accumulated_text,
                    })
                }
            }
            Err(other) => Err(other),
        }
    }
}

async fn send_acp_json(
    stdin: &mut tokio::process::ChildStdin,
    payload: &serde_json::Value,
) -> Result<(), AcpStepError> {
    let mut line = serde_json::to_string(payload)
        .map_err(|err| AcpStepError::Io(format!("failed to serialize agy acp request: {err}")))?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|err| AcpStepError::Io(format!("failed writing to agy acp stdin: {err}")))?;
    stdin
        .flush()
        .await
        .map_err(|err| AcpStepError::Io(format!("failed flushing agy acp stdin: {err}")))
}

struct BoundedAcpReader<R> {
    inner: R,
    pending: Vec<u8>,
    total_bytes: usize,
    max_bytes: usize,
}

impl<R: AsyncRead + Unpin> BoundedAcpReader<R> {
    fn new(inner: R, max_bytes: usize) -> Self {
        Self {
            inner,
            pending: Vec::new(),
            total_bytes: 0,
            max_bytes,
        }
    }

    async fn next_line(&mut self) -> Result<Option<Vec<u8>>, AcpStepError> {
        if let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
            return Ok(Some(self.pending.drain(..=pos).collect()));
        }

        let mut chunk = [0u8; 8 * 1024];
        loop {
            let n =
                self.inner.read(&mut chunk).await.map_err(|err| {
                    AcpStepError::Io(format!("failed reading agy acp stdout: {err}"))
                })?;
            if n == 0 {
                if self.pending.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(std::mem::take(&mut self.pending)));
            }
            self.total_bytes = self.total_bytes.saturating_add(n);
            if self.total_bytes > self.max_bytes {
                return Err(AcpStepError::OutputLimit);
            }
            let old_len = self.pending.len();
            self.pending.extend_from_slice(&chunk[..n]);
            if let Some(rel_nl) = chunk[..n].iter().position(|&b| b == b'\n') {
                return Ok(Some(self.pending.drain(..=old_len + rel_nl).collect()));
            }
        }
    }
}

fn acp_advertises_plan_mode(session_new_result: &serde_json::Value) -> bool {
    let in_modes = session_new_result
        .pointer("/modes/availableModes")
        .and_then(|v| v.as_array())
        .is_some_and(|modes| {
            modes.iter().any(|item| {
                item.as_str() == Some("plan")
                    || item.get("id").and_then(|v| v.as_str()) == Some("plan")
            })
        });
    if in_modes {
        return true;
    }
    session_new_result
        .pointer("/configOptions")
        .and_then(|v| v.as_array())
        .is_some_and(|opts| {
            opts.iter().any(|opt| {
                opt.get("id").and_then(|v| v.as_str()) == Some("mode")
                    && opt
                        .get("options")
                        .and_then(|v| v.as_array())
                        .is_some_and(|vals| {
                            vals.iter().any(|v| {
                                v.get("value").and_then(|val| val.as_str()) == Some("plan")
                            })
                        })
            })
        })
}

async fn read_acp_response<R: AsyncRead + Unpin>(
    reader: &mut BoundedAcpReader<R>,
    stdin: &mut tokio::process::ChildStdin,
    expected_id: u64,
    accumulated_text: &mut String,
) -> Result<serde_json::Value, AcpStepError> {
    loop {
        let Some(line_buf) = reader.next_line().await? else {
            return Err(AcpStepError::Eof);
        };

        let line = String::from_utf8_lossy(&line_buf);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };

        let method = val.get("method").and_then(|v| v.as_str());
        let id = val.get("id").filter(|v| !v.is_null());

        if method.is_some()
            && let Some(req_id) = id
        {
            send_acp_json(
                stdin,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "outcome": {
                            "outcome": "cancelled"
                        }
                    }
                }),
            )
            .await?;
            continue;
        }

        if method == Some("session/update") {
            if let Some(update) = val.pointer("/params/update")
                && update.get("sessionUpdate").and_then(|v| v.as_str())
                    == Some("agent_message_chunk")
                && update.pointer("/content/type").and_then(|v| v.as_str()) == Some("text")
                && let Some(chunk) = update.pointer("/content/text").and_then(|v| v.as_str())
            {
                accumulated_text.push_str(chunk);
            }
            continue;
        }

        if method.is_none() && id.and_then(|v| v.as_u64()) == Some(expected_id) {
            if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
                let detail = err
                    .get("message")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
                    .unwrap_or_else(|| err.to_string());
                return Err(AcpStepError::Rpc(detail));
            }
            return Ok(val
                .get("result")
                .cloned()
                .unwrap_or(serde_json::Value::Null));
        }
    }
}

fn extract_acp_models(session_new_result: &serde_json::Value) -> (Vec<String>, Option<String>) {
    let available = session_new_result
        .pointer("/models/availableModels")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.as_str()
                        .or_else(|| item.get("modelId").and_then(|v| v.as_str()))
                        .or_else(|| item.get("id").and_then(|v| v.as_str()))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let current = session_new_result
        .pointer("/models/currentModelId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (available, current)
}

fn resolve_acp_model_id(
    resolved_model: Option<&str>,
    resolved_effort: Option<AgyEffort>,
    available_models: &[String],
    current_model_id: Option<&str>,
) -> Option<String> {
    match (resolved_model, resolved_effort) {
        (Some(base), Some(effort)) => {
            let slug = format!("{base}-{}", effort.as_str());
            if available_models.is_empty() || available_models.iter().any(|m| m == &slug) {
                Some(slug)
            } else {
                Some(base.to_owned())
            }
        }
        (Some(base), None) => Some(base.to_owned()),
        (None, Some(effort)) => {
            let current = current_model_id?;
            let (base, _) = split_agy_model_effort_suffix(current);
            let slug = format!("{base}-{}", effort.as_str());
            if available_models.iter().any(|m| m == &slug) {
                Some(slug)
            } else {
                None
            }
        }
        (None, None) => None,
    }
}

fn extract_acp_usage(prompt_result: &serde_json::Value) -> TokenUsage {
    let usage = prompt_result.get("usage");
    TokenUsage {
        input_tokens: usage.and_then(|u| {
            u.get("inputTokens")
                .or_else(|| u.get("input_tokens"))
                .and_then(|v| v.as_u64())
        }),
        output_tokens: usage.and_then(|u| {
            u.get("outputTokens")
                .or_else(|| u.get("output_tokens"))
                .and_then(|v| v.as_u64())
        }),
    }
}

pub fn prune_agy_ephemeral_artifacts(
    state_dir: &Path,
    max_age: Duration,
) -> std::io::Result<usize> {
    let app_data_dir = state_dir.join(AGY_APP_DATA_DIR_NAME);
    if !app_data_dir.exists() {
        return Ok(0);
    }

    let now = SystemTime::now();
    let mut removed = 0usize;
    for subdir in AGY_EPHEMERAL_SUBDIRS {
        let dir = app_data_dir.join(subdir);
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_stale_path(&path, now, max_age) {
                continue;
            }
            let outcome = if path.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            if outcome.is_ok() {
                removed += 1;
            }
        }
    }
    for file_name in AGY_EPHEMERAL_FILES {
        let path = app_data_dir.join(file_name);
        if path.is_file() && is_stale_path(&path, now, max_age) && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

fn is_stale_path(path: &Path, now: SystemTime, max_age: Duration) -> bool {
    if max_age.is_zero() {
        return true;
    }
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|mtime| now.duration_since(mtime).ok())
        .is_some_and(|age| age >= max_age)
}

fn sync_unified_session_marker(home: Option<&Path>, app_data_dir: &Path) {
    let dst = app_data_dir.join(AGY_UNIFIED_SESSION_MARKER);
    let source_exists = home.is_some_and(|home_dir| {
        home_dir
            .join(".gemini")
            .join("antigravity-cli")
            .join(AGY_UNIFIED_SESSION_MARKER)
            .exists()
    });
    if source_exists {
        if !dst.exists() {
            let _ = fs::write(&dst, b"");
        }
    } else if dst.exists() {
        let _ = fs::remove_file(&dst);
    }
}

fn agy_binary_candidates() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &["agy.exe", "agy.cmd", "agy.bat", "agy"]
    }
    #[cfg(not(windows))]
    {
        &["agy"]
    }
}

fn standard_agy_dirs() -> Vec<PathBuf> {
    let Some(home) = user_home_dir() else {
        return Vec::new();
    };
    vec![
        home.join(".local").join("bin"),
        home.join(".local").join("share").join("agy"),
    ]
}

fn clamp_agy_effort(requested: AgyEffort, supported: &[AgyEffort]) -> Option<AgyEffort> {
    if supported.is_empty() {
        return None;
    }
    if supported.contains(&requested) {
        return Some(requested);
    }
    supported
        .iter()
        .copied()
        .filter(|candidate| *candidate <= requested)
        .max()
        .or_else(|| supported.iter().copied().min())
}

struct RawAgyModelEntry {
    id: String,
    display_name: Option<String>,
    owned_by: Option<String>,
}

fn parse_raw_agy_model_entries(stdout: &str) -> Vec<RawAgyModelEntry> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        let array = json_val
            .as_array()
            .or_else(|| json_val.get("models").and_then(|v| v.as_array()))
            .or_else(|| json_val.get("data").and_then(|v| v.as_array()));
        if let Some(items) = array {
            let mut out = Vec::new();
            for item in items {
                if let Some(id) = item.as_str() {
                    let id = id.trim();
                    if !id.is_empty() {
                        out.push(RawAgyModelEntry {
                            id: id.to_owned(),
                            display_name: None,
                            owned_by: Some("antigravity".to_owned()),
                        });
                    }
                } else if let Some(id) = item
                    .get("id")
                    .or_else(|| item.get("name"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    out.push(RawAgyModelEntry {
                        id: id.to_owned(),
                        display_name: item
                            .get("display_name")
                            .or_else(|| item.get("displayName"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned),
                        owned_by: item
                            .get("owned_by")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned)
                            .or_else(|| Some("antigravity".to_owned())),
                    });
                }
            }
            return out;
        }
    }

    let mut out = Vec::new();
    for line in trimmed.lines() {
        let cleaned = line.trim().trim_start_matches(['-', '*', '•']).trim();
        if cleaned.is_empty() {
            continue;
        }
        let lower = cleaned.to_ascii_lowercase();
        if lower.starts_with("available models")
            || (lower.starts_with("model") && cleaned.contains("  "))
            || cleaned.chars().all(|c| c == '-' || c == '=')
        {
            continue;
        }
        let (raw_id, display_name) = if let Some((left, right)) = cleaned.split_once('\t') {
            let label = right.trim();
            (left.trim(), (!label.is_empty()).then(|| label.to_owned()))
        } else if let Some((left, right)) = cleaned.split_once("  ") {
            let label = right.trim();
            (left.trim(), (!label.is_empty()).then(|| label.to_owned()))
        } else {
            let Some(token) = cleaned.split_whitespace().next() else {
                continue;
            };
            (token, None)
        };
        let id = raw_id.trim_matches(['`', ',']);
        if !id.is_empty() {
            out.push(RawAgyModelEntry {
                id: id.to_owned(),
                display_name,
                owned_by: Some("antigravity".to_owned()),
            });
        }
    }
    out
}

fn strip_display_name_effort_tag(display_name: &str, effort: AgyEffort) -> Option<&str> {
    let trimmed = display_name.trim();
    let without_close = trimmed.strip_suffix(')')?;
    let (prefix, tag) = without_close.rsplit_once('(')?;
    if AgyEffort::from_suffix(tag) != Some(effort) {
        return None;
    }
    let clean_prefix = prefix.trim_end();
    (!clean_prefix.is_empty()).then_some(clean_prefix)
}

fn split_extra_effort_suffix(id: &str) -> Option<&str> {
    let (base, suffix) = id.rsplit_once('-')?;
    if base.is_empty() {
        return None;
    }
    matches!(suffix.to_ascii_lowercase().as_str(), "none" | "max").then_some(base)
}

fn parse_agy_models_output_with_catalog(
    stdout: &str,
) -> (Vec<AiModelInfo>, HashMap<String, Option<Vec<AgyEffort>>>) {
    let raw_entries = parse_raw_agy_model_entries(stdout);
    let mut effort_family_counts: HashMap<String, usize> = HashMap::new();
    let mut bare_ids: HashMap<String, ()> = HashMap::new();

    for entry in &raw_entries {
        let (base, effort) = split_agy_model_effort_suffix(&entry.id);
        if effort.is_some() {
            *effort_family_counts.entry(base.to_owned()).or_insert(0) += 1;
        } else {
            bare_ids.insert(entry.id.clone(), ());
        }
    }

    let mut models: Vec<AiModelInfo> = Vec::new();
    let mut catalog: HashMap<String, Option<Vec<AgyEffort>>> = HashMap::new();
    let mut saw_effort_enumeration = false;

    for entry in raw_entries {
        let (base, effort) = split_agy_model_effort_suffix(&entry.id);
        if let Some(effort) = effort {
            let has_sibling = effort_family_counts.get(base).copied().unwrap_or(0) >= 2
                || bare_ids.contains_key(base);
            let stripped_display = entry
                .display_name
                .as_deref()
                .and_then(|label| strip_display_name_effort_tag(label, effort));
            let is_known_effort_family =
                known_agy_supported_efforts(base).is_some_and(|levels| !levels.is_empty());

            if has_sibling || stripped_display.is_some() || is_known_effort_family {
                saw_effort_enumeration = true;
                let supported = catalog
                    .entry(base.to_owned())
                    .or_insert_with(|| Some(Vec::new()))
                    .get_or_insert_with(Vec::new);
                if !supported.contains(&effort) {
                    supported.push(effort);
                }
                if !models.iter().any(|existing| existing.id == base) {
                    models.push(AiModelInfo {
                        id: base.to_owned(),
                        display_name: stripped_display.map(str::to_owned),
                        owned_by: entry.owned_by,
                    });
                }
                continue;
            }
        }

        if let Some(base) = split_extra_effort_suffix(&entry.id)
            && effort_family_counts.contains_key(base)
        {
            if !models.iter().any(|existing| existing.id == base) {
                models.push(AiModelInfo {
                    id: base.to_owned(),
                    display_name: None,
                    owned_by: entry.owned_by,
                });
            }
            continue;
        }

        catalog.entry(entry.id.clone()).or_insert(None);
        if !models.iter().any(|existing| existing.id == entry.id) {
            models.push(AiModelInfo {
                id: entry.id,
                display_name: entry.display_name,
                owned_by: entry.owned_by,
            });
        }
    }

    if saw_effort_enumeration {
        for levels in catalog.values_mut() {
            if levels.is_none() {
                *levels = Some(Vec::new());
            }
        }
    }

    (models, catalog)
}

#[cfg(test)]
fn parse_agy_models_output(stdout: &str) -> Vec<AiModelInfo> {
    parse_agy_models_output_with_catalog(stdout).0
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tempfile::TempDir;

    use super::{
        AGY_APP_DATA_DIR_NAME, AGY_UNIFIED_SESSION_MARKER, agy_binary_candidates,
        parse_agy_models_output, prune_agy_ephemeral_artifacts, sync_unified_session_marker,
    };
    use crate::provider::cli_common::locate_binary_in_dirs;

    #[test]
    fn locates_executable_agy_candidate_in_user_dirs() {
        let empty = TempDir::new().expect("empty dir");
        let share_dir = TempDir::new().expect("share dir");
        let candidate_name = agy_binary_candidates()[0];
        let bin_path = share_dir.path().join(candidate_name);
        std::fs::write(&bin_path, "stub").expect("write stub");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&bin_path).expect("meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bin_path, perms).expect("chmod 755");
        }

        assert_eq!(
            locate_binary_in_dirs(
                [empty.path().to_path_buf(), share_dir.path().to_path_buf()],
                agy_binary_candidates(),
            ),
            Some(bin_path)
        );
    }

    #[test]
    fn parses_both_json_and_text_agy_models_output() {
        let json_models = parse_agy_models_output(
            r#"{"models":[{"id":"gemini-4-neon-high","display_name":"Gemini Neon (High)"},{"id":"gemini-4-neon-xhigh","display_name":"Gemini Neon (XHigh)"}]}"#,
        );
        assert_eq!(json_models.len(), 1);
        assert_eq!(json_models[0].id, "gemini-4-neon");
        assert_eq!(json_models[0].display_name.as_deref(), Some("Gemini Neon"));

        let text_models = parse_agy_models_output(
            "Available models:\n- gemini-4-neon (default)\n- gemini-4-carbon\n",
        );
        let ids: Vec<&str> = text_models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["gemini-4-neon", "gemini-4-carbon"]);
    }

    #[test]
    fn mirrors_unified_session_marker_presence_without_reading_contents() {
        let fake_home = TempDir::new().expect("home");
        let isolated = TempDir::new().expect("isolated");
        let source_dir = fake_home.path().join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&source_dir).expect("create source dir");
        let source_marker = source_dir.join(AGY_UNIFIED_SESSION_MARKER);
        let target_marker = isolated.path().join(AGY_UNIFIED_SESSION_MARKER);

        sync_unified_session_marker(Some(fake_home.path()), isolated.path());
        assert!(!target_marker.exists());

        std::fs::write(&source_marker, b"do-not-copy-contents").expect("write source marker");
        sync_unified_session_marker(Some(fake_home.path()), isolated.path());
        assert!(target_marker.exists());
        assert_eq!(
            std::fs::read(&target_marker).expect("read target marker"),
            b""
        );

        std::fs::remove_file(&source_marker).expect("remove source marker");
        sync_unified_session_marker(Some(fake_home.path()), isolated.path());
        assert!(!target_marker.exists());
    }

    #[test]
    fn prunes_ephemeral_agy_subdirectories_and_root_log_files_only() {
        let state = TempDir::new().expect("state");
        let app_data = state.path().join(AGY_APP_DATA_DIR_NAME);
        std::fs::create_dir_all(app_data.join("conversations").join("c1")).expect("conv");
        std::fs::create_dir_all(app_data.join("brain").join("b1")).expect("brain");
        std::fs::create_dir_all(app_data.join("log")).expect("log");
        std::fs::write(app_data.join("log").join("run.log"), "hi").expect("log file");
        std::fs::write(app_data.join("cli.log"), "trace").expect("cli log");
        std::fs::write(app_data.join("conversation_summaries.db"), b"sqlite").expect("db");
        std::fs::write(app_data.join(AGY_UNIFIED_SESSION_MARKER), b"").expect("marker");

        let pruned_future = prune_agy_ephemeral_artifacts(state.path(), Duration::from_secs(3600))
            .expect("prune future");
        assert_eq!(pruned_future, 0);

        let pruned_all =
            prune_agy_ephemeral_artifacts(state.path(), Duration::ZERO).expect("prune all");
        assert_eq!(pruned_all, 5);
        assert!(!app_data.join("cli.log").exists());
        assert!(!app_data.join("conversation_summaries.db").exists());
        assert!(app_data.join(AGY_UNIFIED_SESSION_MARKER).exists());
    }
}

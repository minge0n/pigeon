use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::error::AiError;
use crate::provider::AiProvider;
use crate::settings::{AiProviderKind, DEFAULT_CLAUDE_CLI_TIMEOUT_SECS};
use crate::types::{
    AiRequest, AiResponse, AiRole, AiStream, AiStreamEvent, ProviderAvailability, TokenUsage,
};

#[derive(Clone, Debug)]
pub struct ClaudeAgentCliProvider {
    binary_path: Option<PathBuf>,
    model: Option<String>,
    timeout_secs: u64,
}

impl ClaudeAgentCliProvider {
    pub fn new(binary_path: Option<PathBuf>, model: Option<String>, timeout_secs: u64) -> Self {
        Self {
            binary_path,
            model,
            timeout_secs: if timeout_secs == 0 {
                DEFAULT_CLAUDE_CLI_TIMEOUT_SECS
            } else {
                timeout_secs
            },
        }
    }

    fn resolve_binary(&self) -> Result<PathBuf, AiError> {
        if let Some(path) = &self.binary_path {
            if is_executable_file(path) {
                return Ok(path.clone());
            }
            return Err(AiError::CliNotFound {
                binary: path.display().to_string(),
            });
        }

        locate_binary_on_path().ok_or_else(|| AiError::CliNotFound {
            binary: "claude".to_owned(),
        })
    }

    fn request_timeout(&self, request: &AiRequest) -> Duration {
        match request.timeout_ms {
            Some(ms) => Duration::from_millis(ms.max(1)),
            None => Duration::from_secs(self.timeout_secs),
        }
    }

    fn build_command(
        &self,
        binary: &Path,
        sandbox_dir: &Path,
        request: &AiRequest,
        stream: bool,
    ) -> Result<Command, AiError> {
        let mut cmd = Command::new(binary);
        cmd.current_dir(sandbox_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        cmd.arg("-p");
        // Disable every built-in CLI tool so mail content runs as pure inference.
        cmd.arg("--tools").arg("");

        if stream {
            cmd.arg("--output-format")
                .arg("stream-json")
                .arg("--verbose");
        } else {
            cmd.arg("--output-format").arg("json");
        }

        if let Some(model) = &self.model {
            cmd.arg("--model").arg(model);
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
impl AiProvider for ClaudeAgentCliProvider {
    fn kind(&self) -> AiProviderKind {
        AiProviderKind::ClaudeAgentCli
    }

    async fn complete(&self, request: &AiRequest) -> Result<AiResponse, AiError> {
        let binary = self.resolve_binary()?;
        let sandbox_dir = TempDir::new().map_err(|err| AiError::Subprocess {
            detail: format!("failed to create sandbox temp dir: {err}"),
        })?;
        let prompt = format_stdin_prompt(request);
        let timeout = self.request_timeout(request);

        let mut cmd = self.build_command(&binary, sandbox_dir.path(), request, false)?;
        let mut child = cmd.spawn().map_err(|err| AiError::Subprocess {
            detail: format!("failed to spawn claude CLI: {err}"),
        })?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(prompt.as_bytes())
                .await
                .map_err(|err| AiError::Subprocess {
                    detail: format!("failed to write prompt to claude stdin: {err}"),
                })?;
            let _ = stdin.shutdown().await;
        }

        let output = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| AiError::Timeout {
                provider: AiProviderKind::ClaudeAgentCli,
            })?
            .map_err(|err| AiError::Subprocess {
                detail: format!("failed waiting for claude CLI: {err}"),
            })?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        if !output.status.success() {
            let detail = non_empty_detail(&stderr, &stdout, output.status.code());
            return Err(classify_cli_error(detail));
        }

        parse_cli_json_response(
            &stdout,
            self.model.as_deref().unwrap_or("claude-agent-cli"),
            request.response_schema.is_some(),
        )
    }

    async fn stream(&self, request: &AiRequest) -> Result<AiStream, AiError> {
        let binary = self.resolve_binary()?;
        let sandbox_dir = TempDir::new().map_err(|err| AiError::Subprocess {
            detail: format!("failed to create sandbox temp dir: {err}"),
        })?;
        let prompt = format_stdin_prompt(request);
        let default_model = self
            .model
            .clone()
            .unwrap_or_else(|| "claude-agent-cli".to_owned());
        let expects_structured = request.response_schema.is_some();

        let mut cmd = self.build_command(&binary, sandbox_dir.path(), request, true)?;
        let mut child = cmd.spawn().map_err(|err| AiError::Subprocess {
            detail: format!("failed to spawn claude CLI: {err}"),
        })?;

        let mut stdin = child.stdin.take().ok_or_else(|| AiError::Subprocess {
            detail: "claude CLI stdin unavailable".to_owned(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| AiError::Subprocess {
            detail: "claude CLI stdout unavailable".to_owned(),
        })?;
        let mut stderr = child.stderr.take();

        stdin
            .write_all(prompt.as_bytes())
            .await
            .map_err(|err| AiError::Subprocess {
                detail: format!("failed to write prompt to claude stdin: {err}"),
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
                    Some("content_block_delta") => {
                        if let Some(delta) = val
                            .pointer("/delta/text")
                            .or_else(|| val.pointer("/delta/partial_json"))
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
                        if let Some(blocks) =
                            val.pointer("/message/content").and_then(|v| v.as_array())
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
                                .and_then(|v| v.as_str())
                                .unwrap_or("claude CLI returned an error")
                                .to_owned();
                            let _ = tx
                                .send(AiStreamEvent::Error(classify_cli_error(detail)))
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
                        } else if let Some(text) = val.get("result").and_then(|v| v.as_str())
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
                    let detail = non_empty_detail(&stderr_buf, "", exit.code());
                    let _ = tx
                        .send(AiStreamEvent::Error(classify_cli_error(detail)))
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

        let mut cmd = Command::new(&binary);
        cmd.args(["auth", "status"])
            .current_dir(sandbox_dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let output = match tokio::time::timeout(Duration::from_secs(10), cmd.output()).await {
            Ok(Ok(out)) => out,
            Ok(Err(err)) => {
                return Ok(ProviderAvailability {
                    available: false,
                    authenticated: false,
                    detail: Some(err.to_string()),
                });
            }
            Err(_) => {
                return Ok(ProviderAvailability {
                    available: true,
                    authenticated: false,
                    detail: Some("claude auth status timed out".to_owned()),
                });
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();

        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&stdout)
            && let Some(logged_in) = parsed
                .get("loggedIn")
                .or_else(|| parsed.get("logged_in"))
                .and_then(|v| v.as_bool())
        {
            return Ok(ProviderAvailability {
                available: true,
                authenticated: logged_in,
                detail: if logged_in {
                    None
                } else {
                    Some("claude CLI is not logged in".to_owned())
                },
            });
        }

        let authenticated = output.status.success() && !looks_like_auth_failure(&stdout);
        let detail = if authenticated {
            None
        } else {
            Some(non_empty_detail(&stderr, &stdout, output.status.code()))
        };
        Ok(ProviderAvailability {
            available: true,
            authenticated,
            detail,
        })
    }
}

fn format_stdin_prompt(request: &AiRequest) -> String {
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

fn parse_cli_json_response(
    stdout: &str,
    default_model: &str,
    expects_structured: bool,
) -> Result<AiResponse, AiError> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err(AiError::Subprocess {
            detail: "claude CLI returned empty output".to_owned(),
        });
    }

    let envelope = extract_result_envelope(trimmed)?;
    if envelope.is_error.unwrap_or(false) {
        let detail = envelope
            .result
            .unwrap_or_else(|| "claude CLI reported an error".to_owned());
        return Err(classify_cli_error(detail));
    }

    let text = if expects_structured
        && let Some(structured) = envelope.structured_output.filter(|v| !v.is_null())
    {
        serde_json::to_string(&structured).map_err(|err| AiError::StructuredOutputInvalid {
            detail: err.to_string(),
            raw_output: trimmed.to_owned(),
        })?
    } else {
        envelope.result.unwrap_or_default()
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

fn extract_result_envelope(trimmed: &str) -> Result<CliResultEnvelope, AiError> {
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
        detail: "failed to parse claude CLI JSON output".to_owned(),
    })
}

fn classify_cli_error(detail: String) -> AiError {
    if looks_like_auth_failure(&detail) {
        AiError::AuthRequired {
            provider: AiProviderKind::ClaudeAgentCli,
            detail,
        }
    } else {
        AiError::Subprocess { detail }
    }
}

fn looks_like_auth_failure(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("not logged in")
        || lower.contains("auth login")
        || lower.contains("unauthorized")
        || lower.contains("unauthenticated")
        || lower.contains("authentication")
        || lower.contains("invalid api key")
}

fn non_empty_detail(stderr: &str, stdout: &str, code: Option<i32>) -> String {
    let err_trimmed = stderr.trim();
    if !err_trimmed.is_empty() {
        return err_trimmed.to_owned();
    }
    let out_trimmed = stdout.trim();
    if !out_trimmed.is_empty() {
        return out_trimmed.to_owned();
    }
    match code {
        Some(c) => format!("claude CLI exited with status {c}"),
        None => "claude CLI terminated by signal".to_owned(),
    }
}

fn locate_binary_on_path() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    locate_binary_in_dirs(std::env::split_paths(&path_var))
}

fn locate_binary_in_dirs(dirs: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    let candidates = binary_candidates();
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

fn binary_candidates() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &["claude.exe", "claude.cmd", "claude.bat", "claude"]
    }
    #[cfg(not(windows))]
    {
        &["claude"]
    }
}

fn is_executable_file(path: &Path) -> bool {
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

#[derive(Deserialize)]
struct CliResultEnvelope {
    subtype: Option<String>,
    is_error: Option<bool>,
    result: Option<String>,
    structured_output: Option<serde_json::Value>,
    model: Option<String>,
    usage: Option<CliUsage>,
}

#[derive(Deserialize)]
struct CliUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::{binary_candidates, locate_binary_in_dirs};

    #[test]
    fn locates_executable_claude_candidate_in_search_dirs() {
        let empty = TempDir::new().expect("empty dir");
        let populated = TempDir::new().expect("populated dir");
        let candidate_name = binary_candidates()[0];
        let bin_path = populated.path().join(candidate_name);
        std::fs::write(&bin_path, "stub").expect("write stub");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&bin_path).expect("meta").permissions();
            perms.set_mode(0o644);
            std::fs::set_permissions(&bin_path, perms).expect("chmod 644");
            assert_eq!(
                locate_binary_in_dirs([empty.path().to_path_buf(), populated.path().to_path_buf()]),
                None
            );

            let mut exec_perms = std::fs::metadata(&bin_path).expect("meta").permissions();
            exec_perms.set_mode(0o755);
            std::fs::set_permissions(&bin_path, exec_perms).expect("chmod 755");
        }

        assert_eq!(
            locate_binary_in_dirs([empty.path().to_path_buf(), populated.path().to_path_buf()]),
            Some(bin_path)
        );
    }
}

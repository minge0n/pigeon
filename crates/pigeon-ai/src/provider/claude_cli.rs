use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use tempfile::TempDir;
use tokio::process::Command;

use crate::error::AiError;
use crate::image_prepare::prepare_request_images_for_provider;
use crate::provider::AiProvider;
use crate::provider::cli_common::{
    CliOutputResult, CliReactContentBlock, CliRunSpec, apply_sanitized_cli_env,
    build_cli_react_prompt_blocks, classify_cli_error, complete_cli_react_tool_turn,
    format_stdin_prompt, looks_like_auth_failure, non_empty_detail, parse_cli_react_response,
    prepare_sandboxed_command, resolve_binary, run_cli_complete, run_cli_output,
    run_cli_output_with_stdin, run_cli_stream, user_home_dir,
};
use crate::settings::{AiProviderKind, DEFAULT_CLAUDE_CLI_TIMEOUT_SECS};
use crate::types::{
    AiModelInfo, AiRequest, AiResponse, AiStream, ProviderAvailability, ProviderToolTurnRequest,
    ProviderToolTurnResponse,
};

const CLAUDE_INITIALIZE_CONTROL_REQUEST: &str = "{\"type\":\"control_request\",\"request_id\":\"1\",\"request\":{\"subtype\":\"initialize\"}}\n";

#[derive(Clone, Debug)]
pub struct ClaudeAgentCliProvider {
    binary_path: Option<PathBuf>,
    model: Option<String>,
    timeout_secs: u64,
    probe_timeout: Duration,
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
            probe_timeout: Duration::from_secs(10),
        }
    }

    pub fn with_probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = timeout.max(Duration::from_millis(1));
        self
    }

    fn resolve_binary(&self) -> Result<PathBuf, AiError> {
        resolve_binary(
            self.binary_path.as_deref(),
            "claude",
            binary_candidates(),
            standard_claude_dirs(),
        )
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
        let mut cmd = prepare_sandboxed_command(binary, sandbox_dir);

        cmd.arg("-p")
            .arg("--no-session-persistence")
            .arg("--tools")
            .arg("")
            .arg("--strict-mcp-config")
            .arg("--setting-sources")
            .arg("")
            .arg("--disable-slash-commands")
            .arg("--no-chrome");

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
        let cmd = self.build_command(&binary, sandbox_dir.path(), request, false)?;

        let spec = CliRunSpec {
            provider: AiProviderKind::ClaudeAgentCli,
            cli_label: "claude CLI",
            default_model: self
                .model
                .clone()
                .unwrap_or_else(|| "claude-agent-cli".to_owned()),
            expects_structured: request.response_schema.is_some(),
        };
        run_cli_complete(cmd, sandbox_dir, None, &prompt, timeout, &spec).await
    }

    async fn stream(&self, request: &AiRequest) -> Result<AiStream, AiError> {
        let binary = self.resolve_binary()?;
        let sandbox_dir = TempDir::new().map_err(|err| AiError::Subprocess {
            detail: format!("failed to create sandbox temp dir: {err}"),
        })?;
        let prompt = format_stdin_prompt(request);
        let timeout = self.request_timeout(request);
        let cmd = self.build_command(&binary, sandbox_dir.path(), request, true)?;
        let spec = CliRunSpec {
            provider: AiProviderKind::ClaudeAgentCli,
            cli_label: "claude CLI",
            default_model: self
                .model
                .clone()
                .unwrap_or_else(|| "claude-agent-cli".to_owned()),
            expects_structured: request.response_schema.is_some(),
        };

        run_cli_stream(cmd, sandbox_dir, None, &prompt, timeout, spec).await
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
        apply_sanitized_cli_env(&mut cmd);
        cmd.args(["auth", "status"]).current_dir(sandbox_dir.path());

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
            Some(non_empty_detail(
                &stderr,
                &stdout,
                output.status.code(),
                "claude CLI",
            ))
        };
        Ok(ProviderAvailability {
            available: true,
            authenticated,
            detail,
        })
    }

    async fn list_models(&self) -> Result<Vec<AiModelInfo>, AiError> {
        let binary = self.resolve_binary()?;
        let sandbox_dir = TempDir::new().map_err(|err| AiError::Subprocess {
            detail: format!("failed to create sandbox temp dir: {err}"),
        })?;

        let mut cmd = prepare_sandboxed_command(&binary, sandbox_dir.path());
        cmd.arg("-p")
            .arg("--no-session-persistence")
            .arg("--tools")
            .arg("")
            .arg("--strict-mcp-config")
            .arg("--setting-sources")
            .arg("")
            .arg("--disable-slash-commands")
            .arg("--no-chrome")
            .arg("--input-format")
            .arg("stream-json")
            .arg("--output-format")
            .arg("stream-json")
            .arg("--verbose");

        let output = match run_cli_output_with_stdin(
            cmd,
            CLAUDE_INITIALIZE_CONTROL_REQUEST.as_bytes(),
            Duration::from_secs(15),
        )
        .await
        {
            CliOutputResult::Completed(out) => out,
            CliOutputResult::TimedOut => {
                return Err(AiError::Timeout {
                    provider: AiProviderKind::ClaudeAgentCli,
                });
            }
            CliOutputResult::SpawnOrIo(err) => {
                return Err(AiError::Subprocess {
                    detail: format!("failed running claude initialize for model list: {err}"),
                });
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            let detail = non_empty_detail(&stderr, &stdout, output.status.code(), "claude CLI");
            return Err(classify_cli_error(AiProviderKind::ClaudeAgentCli, detail));
        }

        parse_claude_initialize_models(&stdout)
    }

    async fn complete_tool_turn(
        &self,
        request: &ProviderToolTurnRequest,
    ) -> Result<ProviderToolTurnResponse, AiError> {
        if !request.has_images() {
            return complete_cli_react_tool_turn(self, request).await;
        }

        let prepared =
            prepare_request_images_for_provider(AiProviderKind::ClaudeAgentCli, request).await?;
        let (ai_req, prompt_blocks) = build_cli_react_prompt_blocks(prepared.as_ref(), false)?;
        let binary = self.resolve_binary()?;
        let sandbox_dir = TempDir::new().map_err(|err| AiError::Subprocess {
            detail: format!("failed to create sandbox temp dir: {err}"),
        })?;
        let timeout = self.request_timeout(&ai_req);

        let mut cmd = self.build_command(&binary, sandbox_dir.path(), &ai_req, true)?;
        cmd.arg("--input-format").arg("stream-json");

        let content_blocks: Vec<serde_json::Value> = prompt_blocks
            .into_iter()
            .map(|block| match block {
                CliReactContentBlock::Text(text) => serde_json::json!({
                    "type": "text",
                    "text": text,
                }),
                CliReactContentBlock::Image(img) => serde_json::json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": img.media_type,
                        "data": img.data_base64,
                    }
                }),
            })
            .collect();
        let mut stdin_line = serde_json::to_string(&serde_json::json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": content_blocks,
            }
        }))
        .map_err(|err| {
            AiError::InvalidRequest(format!("failed to serialize stream-json: {err}"))
        })?;
        stdin_line.push('\n');

        let spec = CliRunSpec {
            provider: AiProviderKind::ClaudeAgentCli,
            cli_label: "claude CLI",
            default_model: self
                .model
                .clone()
                .unwrap_or_else(|| "claude-agent-cli".to_owned()),
            expects_structured: ai_req.response_schema.is_some(),
        };
        let raw = run_cli_complete(cmd, sandbox_dir, None, &stdin_line, timeout, &spec).await?;
        parse_cli_react_response(raw)
    }
}

fn parse_claude_initialize_models(stdout: &str) -> Result<Vec<AiModelInfo>, AiError> {
    let mut result_error: Option<String> = None;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if val.get("type").and_then(|v| v.as_str()) == Some("result")
            && val.get("is_error").and_then(|v| v.as_bool()) == Some(true)
        {
            result_error = val
                .get("result")
                .or_else(|| val.get("error"))
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            continue;
        }
        if val.get("type").and_then(|v| v.as_str()) != Some("control_response") {
            continue;
        }
        let Some(resp) = val.get("response") else {
            continue;
        };
        if resp.get("subtype").and_then(|v| v.as_str()) == Some("error") {
            let detail = resp
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("claude CLI initialize failed")
                .to_owned();
            return Err(classify_cli_error(AiProviderKind::ClaudeAgentCli, detail));
        }
        let Some(items) = resp
            .get("response")
            .and_then(|inner| inner.get("models"))
            .and_then(|m| m.as_array())
        else {
            return Ok(Vec::new());
        };

        let mut models: Vec<AiModelInfo> = Vec::new();
        let mut default_candidate: Option<AiModelInfo> = None;

        for item in items {
            let raw_value = item
                .get("value")
                .or_else(|| item.get("id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let resolved = item
                .get("resolvedModel")
                .or_else(|| item.get("resolved_model"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let display_name = item
                .get("displayName")
                .or_else(|| item.get("display_name"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);

            let is_default_alias = raw_value.is_some_and(|v| v.eq_ignore_ascii_case("default"));
            if is_default_alias {
                if let Some(id) = resolved {
                    default_candidate = Some(AiModelInfo {
                        id: id.to_owned(),
                        display_name: None,
                        owned_by: Some("anthropic".to_owned()),
                    });
                }
                continue;
            }

            let Some(id) = resolved.or(raw_value) else {
                continue;
            };
            if !models.iter().any(|existing| existing.id == id) {
                models.push(AiModelInfo {
                    id: id.to_owned(),
                    display_name,
                    owned_by: Some("anthropic".to_owned()),
                });
            }
        }

        if let Some(candidate) = default_candidate
            && !models.iter().any(|existing| existing.id == candidate.id)
        {
            models.insert(0, candidate);
        }

        return Ok(models);
    }

    if let Some(detail) = result_error {
        return Err(classify_cli_error(AiProviderKind::ClaudeAgentCli, detail));
    }

    Ok(Vec::new())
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

fn standard_claude_dirs() -> Vec<PathBuf> {
    let home = user_home_dir();
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    standard_claude_dirs_from(home.as_deref(), appdata.as_deref())
}

fn standard_claude_dirs_from(home: Option<&Path>, appdata: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(windows)]
    {
        if let Some(home) = home {
            dirs.push(home.join(".local").join("bin"));
        }
        if let Some(appdata) = appdata {
            dirs.push(appdata.join("npm"));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = appdata;
        if let Some(home) = home {
            dirs.push(home.join(".local").join("bin"));
            dirs.push(home.join(".claude").join("local"));
        }
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
    }
    dirs
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::{binary_candidates, standard_claude_dirs_from};
    use crate::provider::cli_common::locate_binary_in_dirs;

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
                locate_binary_in_dirs(
                    [empty.path().to_path_buf(), populated.path().to_path_buf()],
                    binary_candidates(),
                ),
                None
            );

            let mut exec_perms = std::fs::metadata(&bin_path).expect("meta").permissions();
            exec_perms.set_mode(0o755);
            std::fs::set_permissions(&bin_path, exec_perms).expect("chmod 755");
        }

        assert_eq!(
            locate_binary_in_dirs(
                [empty.path().to_path_buf(), populated.path().to_path_buf()],
                binary_candidates(),
            ),
            Some(bin_path)
        );
    }

    #[test]
    fn finder_fallback_dirs_discover_claude_outside_minimal_path() {
        let fake_home = TempDir::new().expect("home dir");
        let local_bin = fake_home.path().join(".local").join("bin");
        std::fs::create_dir_all(&local_bin).expect("mkdir .local/bin");
        let candidate = local_bin.join(binary_candidates()[0]);
        std::fs::write(&candidate, "#!/bin/sh\n").expect("write stub");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&candidate).expect("meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&candidate, perms).expect("chmod 755");
        }

        let fallback = standard_claude_dirs_from(Some(fake_home.path()), None);
        assert_eq!(
            locate_binary_in_dirs(fallback, binary_candidates()),
            Some(candidate)
        );

        #[cfg(not(windows))]
        {
            let dirs = standard_claude_dirs_from(Some(fake_home.path()), None);
            assert!(dirs.contains(&fake_home.path().join(".claude").join("local")));
            assert!(dirs.contains(&std::path::PathBuf::from("/opt/homebrew/bin")));
            assert!(dirs.contains(&std::path::PathBuf::from("/usr/local/bin")));
        }
    }
}

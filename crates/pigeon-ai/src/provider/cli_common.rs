use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;

pub const MAX_CLI_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const CLI_READ_CHUNK_BYTES: usize = 8 * 1024;

use crate::error::AiError;
use crate::json_extract::parse_structured_json;
use crate::prompt_safety::{UNTRUSTED_MAIL_DATA_INSTRUCTION, wrap_untrusted_mail_data};
use crate::provider::AiProvider;
use crate::settings::AiProviderKind;
use crate::types::{
    AiMessage, AiRequest, AiResponse, AiRole, AiStream, AiStreamEvent, ChatImageAttachment,
    ChatTranscriptMessage, JsonSchemaSpec, ProviderToolTurnRequest, ProviderToolTurnResponse,
    TokenUsage, ToolCallRequest,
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
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && may_execute(&meta))
}

#[cfg(unix)]
fn may_execute(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn may_execute(_: &std::fs::Metadata) -> bool {
    true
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

#[cfg(unix)]
const SAFE_CLI_ENV_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "COLORTERM",
    "TZ",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "ANTHROPIC_CONFIG_DIR",
    "CLAUDE_CONFIG_DIR",
    "GEMINI_CLI_HOME",
];

#[cfg(windows)]
const SAFE_CLI_ENV_VARS: &[&str] = &[
    "PATH",
    "Path",
    "PATHEXT",
    "SYSTEMROOT",
    "SystemRoot",
    "WINDIR",
    "COMSPEC",
    "ComSpec",
    "USERPROFILE",
    "HOME",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "USERNAME",
    "OS",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
];

pub fn apply_sanitized_cli_env(cmd: &mut Command) {
    cmd.env_clear();
    for key in SAFE_CLI_ENV_VARS {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
}

pub fn prepare_sandboxed_command(binary: &Path, sandbox_dir: &Path) -> Command {
    let mut cmd = Command::new(binary);
    apply_sanitized_cli_env(&mut cmd);
    cmd.current_dir(sandbox_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn kill_process_tree_sync(pid: u32) {
    #[cfg(unix)]
    {
        let pgid_target = format!("-{pid}");
        let _ = std::process::Command::new("/bin/kill")
            .args(["-TERM", "--", &pgid_target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = std::process::Command::new("/bin/kill")
            .args(["-KILL", "--", &pgid_target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let system_root = std::env::var_os("SystemRoot")
            .or_else(|| std::env::var_os("SYSTEMROOT"))
            .filter(|val| !val.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let taskkill = system_root.join("System32").join("taskkill.exe");
        let _ = std::process::Command::new(taskkill)
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub(crate) struct ChildTreeGuard {
    pid: Option<u32>,
}

impl ChildTreeGuard {
    pub(crate) fn new(child: &tokio::process::Child) -> Self {
        Self { pid: child.id() }
    }

    pub(crate) fn disarm(&mut self) {
        self.pid = None;
    }

    pub(crate) fn terminate_group_after_exit(&mut self) {
        if let Some(pid) = self.pid.take() {
            kill_process_tree_sync(pid);
        }
    }

    pub(crate) async fn terminate_and_reap(&mut self, child: &mut tokio::process::Child) {
        if let Some(pid) = self.pid.take() {
            kill_process_tree_sync(pid);
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

impl Drop for ChildTreeGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            kill_process_tree_sync(pid);
        }
    }
}

pub struct CliRunSpec {
    pub provider: AiProviderKind,
    pub cli_label: &'static str,
    pub default_model: String,
    pub expects_structured: bool,
}

pub(crate) enum BoundedReadError {
    Io(std::io::Error),
    LimitExceeded,
}

pub(crate) async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedReadError> {
    let mut out = Vec::new();
    let mut chunk = [0u8; CLI_READ_CHUNK_BYTES];
    loop {
        let n = reader
            .read(&mut chunk)
            .await
            .map_err(BoundedReadError::Io)?;
        if n == 0 {
            return Ok(out);
        }
        if out.len().saturating_add(n) > max_bytes {
            return Err(BoundedReadError::LimitExceeded);
        }
        out.extend_from_slice(&chunk[..n]);
    }
}

async fn write_stdin_allowing_early_exit(
    mut stdin: tokio::process::ChildStdin,
    payload: &[u8],
    cli_label: &'static str,
) -> Result<(), AiError> {
    if let Err(err) = stdin.write_all(payload).await
        && err.kind() != ErrorKind::BrokenPipe
    {
        return Err(AiError::Subprocess {
            detail: format!("failed to write prompt to {cli_label} stdin: {err}"),
        });
    }
    let _ = stdin.shutdown().await;
    Ok(())
}

pub enum CliOutputResult {
    Completed(std::process::Output),
    SpawnOrIo(std::io::Error),
    TimedOut,
}

pub async fn run_cli_output(cmd: Command, timeout: Duration) -> CliOutputResult {
    run_cli_output_inner(cmd, None, timeout).await
}

pub async fn run_cli_output_with_stdin(
    cmd: Command,
    stdin_payload: &[u8],
    timeout: Duration,
) -> CliOutputResult {
    run_cli_output_inner(cmd, Some(stdin_payload), timeout).await
}

async fn run_cli_output_inner(
    mut cmd: Command,
    stdin_payload: Option<&[u8]>,
    timeout: Duration,
) -> CliOutputResult {
    cmd.stdin(if stdin_payload.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => return CliOutputResult::SpawnOrIo(err),
    };
    let mut tree_guard = ChildTreeGuard::new(&child);

    let stdin = child.stdin.take();
    let Some(stdout) = child.stdout.take() else {
        tree_guard.terminate_and_reap(&mut child).await;
        return CliOutputResult::SpawnOrIo(std::io::Error::other("child stdout unavailable"));
    };
    let Some(stderr) = child.stderr.take() else {
        tree_guard.terminate_and_reap(&mut child).await;
        return CliOutputResult::SpawnOrIo(std::io::Error::other("child stderr unavailable"));
    };

    let collect = async {
        let stdin_fut = async {
            if let (Some(mut pipe), Some(payload)) = (stdin, stdin_payload) {
                if let Err(err) = pipe.write_all(payload).await
                    && err.kind() != ErrorKind::BrokenPipe
                {
                    return Err(err);
                }
                let _ = pipe.shutdown().await;
            }
            Ok::<(), std::io::Error>(())
        };
        let stdout_fut = async {
            read_bounded(stdout, MAX_CLI_OUTPUT_BYTES)
                .await
                .map_err(|err| match err {
                    BoundedReadError::Io(io_err) => io_err,
                    BoundedReadError::LimitExceeded => {
                        std::io::Error::other("probe stdout exceeded limit")
                    }
                })
        };
        let stderr_fut = async {
            read_bounded(stderr, MAX_CLI_OUTPUT_BYTES)
                .await
                .map_err(|err| match err {
                    BoundedReadError::Io(io_err) => io_err,
                    BoundedReadError::LimitExceeded => {
                        std::io::Error::other("probe stderr exceeded limit")
                    }
                })
        };
        let ((), stdout_bytes, stderr_bytes) = tokio::try_join!(stdin_fut, stdout_fut, stderr_fut)?;
        let status = child.wait().await?;
        Ok::<std::process::Output, std::io::Error>(std::process::Output {
            status,
            stdout: stdout_bytes,
            stderr: stderr_bytes,
        })
    };

    match tokio::time::timeout(timeout, collect).await {
        Ok(Ok(output)) => {
            tree_guard.terminate_group_after_exit();
            CliOutputResult::Completed(output)
        }
        Ok(Err(err)) => {
            tree_guard.terminate_and_reap(&mut child).await;
            CliOutputResult::SpawnOrIo(err)
        }
        Err(_) => {
            tree_guard.terminate_and_reap(&mut child).await;
            CliOutputResult::TimedOut
        }
    }
}

pub async fn run_cli_complete(
    mut cmd: Command,
    sandbox_dir: TempDir,
    extra_guard: Option<TempDir>,
    prompt: &str,
    timeout: Duration,
    spec: &CliRunSpec,
) -> Result<AiResponse, AiError> {
    let _sandbox_guard = sandbox_dir;
    let _extra_guard = extra_guard;
    let mut child = cmd.spawn().map_err(|err| AiError::Subprocess {
        detail: format!("failed to spawn {}: {err}", spec.cli_label),
    })?;
    let mut tree_guard = ChildTreeGuard::new(&child);

    let stdin = child.stdin.take();
    let stdout = child.stdout.take().ok_or_else(|| AiError::Subprocess {
        detail: format!("{} stdout unavailable", spec.cli_label),
    })?;
    let stderr = child.stderr.take().ok_or_else(|| AiError::Subprocess {
        detail: format!("{} stderr unavailable", spec.cli_label),
    })?;

    let io_and_wait = async {
        let stdin_fut = async {
            if let Some(stdin) = stdin {
                write_stdin_allowing_early_exit(stdin, prompt.as_bytes(), spec.cli_label).await?;
            }
            Ok::<(), AiError>(())
        };
        let stdout_fut = async {
            read_bounded(stdout, MAX_CLI_OUTPUT_BYTES)
                .await
                .map_err(|err| match err {
                    BoundedReadError::LimitExceeded => AiError::Subprocess {
                        detail: format!(
                            "{} stdout exceeded {} bytes limit",
                            spec.cli_label, MAX_CLI_OUTPUT_BYTES
                        ),
                    },
                    BoundedReadError::Io(io_err) => AiError::Subprocess {
                        detail: format!("failed reading {} stdout: {io_err}", spec.cli_label),
                    },
                })
        };
        let stderr_fut = async {
            read_bounded(stderr, MAX_CLI_OUTPUT_BYTES)
                .await
                .map_err(|err| match err {
                    BoundedReadError::LimitExceeded => AiError::Subprocess {
                        detail: format!(
                            "{} stderr exceeded {} bytes limit",
                            spec.cli_label, MAX_CLI_OUTPUT_BYTES
                        ),
                    },
                    BoundedReadError::Io(io_err) => AiError::Subprocess {
                        detail: format!("failed reading {} stderr: {io_err}", spec.cli_label),
                    },
                })
        };

        let (_, stdout_bytes, stderr_bytes) = tokio::try_join!(stdin_fut, stdout_fut, stderr_fut)?;
        let status = child.wait().await.map_err(|err| AiError::Subprocess {
            detail: format!("failed waiting for {}: {err}", spec.cli_label),
        })?;
        Ok::<(std::process::ExitStatus, Vec<u8>, Vec<u8>), AiError>((
            status,
            stdout_bytes,
            stderr_bytes,
        ))
    };

    let (status, stdout_bytes, stderr_bytes) =
        match tokio::time::timeout(timeout, io_and_wait).await {
            Ok(Ok(result)) => {
                tree_guard.terminate_group_after_exit();
                result
            }
            Ok(Err(err)) => {
                tree_guard.terminate_and_reap(&mut child).await;
                return Err(err);
            }
            Err(_) => {
                tree_guard.terminate_and_reap(&mut child).await;
                return Err(AiError::Timeout {
                    provider: spec.provider,
                });
            }
        };

    let stdout = String::from_utf8_lossy(&stdout_bytes).to_string();
    let stderr = String::from_utf8_lossy(&stderr_bytes).to_string();

    if !status.success() {
        let detail = non_empty_detail(&stderr, &stdout, status.code(), spec.cli_label);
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
    extra_guard: Option<TempDir>,
    prompt: &str,
    timeout: Duration,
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
    let mut tree_guard = ChildTreeGuard::new(&child);

    let stdin = child.stdin.take().ok_or_else(|| AiError::Subprocess {
        detail: format!("{cli_label} stdin unavailable"),
    })?;
    let mut stdout = child.stdout.take().ok_or_else(|| AiError::Subprocess {
        detail: format!("{cli_label} stdout unavailable"),
    })?;
    let stderr = child.stderr.take().ok_or_else(|| AiError::Subprocess {
        detail: format!("{cli_label} stderr unavailable"),
    })?;

    let prompt_bytes = prompt.as_bytes().to_vec();
    let (tx, rx) = mpsc::channel(32);
    let producer = tokio::spawn(async move {
        let _sandbox_guard = sandbox_dir;
        let _extra_guard = extra_guard;
        let deadline = tokio::time::Instant::now() + timeout;

        let stdin_task = tokio::spawn(async move {
            tokio::time::timeout_at(
                deadline,
                write_stdin_allowing_early_exit(stdin, &prompt_bytes, cli_label),
            )
            .await
        });
        let stderr_task =
            tokio::spawn(async move { read_bounded(stderr, MAX_CLI_OUTPUT_BYTES).await });

        let mut line_buf: Vec<u8> = Vec::new();
        let mut read_chunk = [0u8; CLI_READ_CHUNK_BYTES];
        let mut total_stdout_bytes = 0usize;
        let mut accumulated = String::new();
        let mut usage = TokenUsage::default();
        let mut final_result_text: Option<String> = None;
        let mut saw_stream_delta = false;

        loop {
            let n = match tokio::time::timeout_at(deadline, stdout.read(&mut read_chunk)).await {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => n,
                Ok(Err(err)) => {
                    tree_guard.terminate_and_reap(&mut child).await;
                    let _ = tx
                        .send(AiStreamEvent::Error(AiError::Subprocess {
                            detail: format!("failed reading {cli_label} stdout: {err}"),
                        }))
                        .await;
                    return;
                }
                Err(_) => {
                    tree_guard.terminate_and_reap(&mut child).await;
                    let _ = tx
                        .send(AiStreamEvent::Error(AiError::Timeout { provider }))
                        .await;
                    return;
                }
            };
            total_stdout_bytes = total_stdout_bytes.saturating_add(n);
            if total_stdout_bytes > MAX_CLI_OUTPUT_BYTES {
                tree_guard.terminate_and_reap(&mut child).await;
                let _ = tx
                    .send(AiStreamEvent::Error(AiError::Subprocess {
                        detail: format!(
                            "{cli_label} stdout exceeded {MAX_CLI_OUTPUT_BYTES} bytes limit"
                        ),
                    }))
                    .await;
                return;
            }
            line_buf.extend_from_slice(&read_chunk[..n]);

            while let Some(newline_pos) = line_buf.iter().position(|&b| b == b'\n') {
                let mut raw_line: Vec<u8> = line_buf.drain(..=newline_pos).collect();
                raw_line.pop();
                if raw_line.last() == Some(&b'\r') {
                    raw_line.pop();
                }
                let line = String::from_utf8_lossy(&raw_line);
                if handle_stream_json_line(
                    line.trim(),
                    provider,
                    expects_structured,
                    &mut accumulated,
                    &mut usage,
                    &mut final_result_text,
                    &mut saw_stream_delta,
                    &tx,
                )
                .await
                {
                    tree_guard.terminate_and_reap(&mut child).await;
                    return;
                }
            }
        }

        if !line_buf.is_empty() {
            if line_buf.last() == Some(&b'\r') {
                line_buf.pop();
            }
            let line = String::from_utf8_lossy(&line_buf);
            if handle_stream_json_line(
                line.trim(),
                provider,
                expects_structured,
                &mut accumulated,
                &mut usage,
                &mut final_result_text,
                &mut saw_stream_delta,
                &tx,
            )
            .await
            {
                tree_guard.terminate_and_reap(&mut child).await;
                return;
            }
        }

        match tokio::time::timeout_at(deadline, stdin_task).await {
            Ok(Ok(Ok(Ok(())))) => {}
            Ok(Ok(Ok(Err(err)))) => {
                tree_guard.terminate_and_reap(&mut child).await;
                let _ = tx.send(AiStreamEvent::Error(err)).await;
                return;
            }
            Ok(Ok(Err(_))) | Err(_) => {
                tree_guard.terminate_and_reap(&mut child).await;
                let _ = tx
                    .send(AiStreamEvent::Error(AiError::Timeout { provider }))
                    .await;
                return;
            }
            Ok(Err(_)) => {}
        }

        let status = match tokio::time::timeout_at(deadline, child.wait()).await {
            Ok(res) => {
                tree_guard.disarm();
                res
            }
            Err(_) => {
                tree_guard.terminate_and_reap(&mut child).await;
                let _ = tx
                    .send(AiStreamEvent::Error(AiError::Timeout { provider }))
                    .await;
                return;
            }
        };
        let stderr_buf = match tokio::time::timeout_at(deadline, stderr_task).await {
            Ok(Ok(Ok(bytes))) => String::from_utf8_lossy(&bytes).to_string(),
            Ok(Ok(Err(BoundedReadError::LimitExceeded))) => {
                let _ = tx
                    .send(AiStreamEvent::Error(AiError::Subprocess {
                        detail: format!(
                            "{cli_label} stderr exceeded {MAX_CLI_OUTPUT_BYTES} bytes limit"
                        ),
                    }))
                    .await;
                return;
            }
            Err(_) => {
                tree_guard.terminate_and_reap(&mut child).await;
                let _ = tx
                    .send(AiStreamEvent::Error(AiError::Timeout { provider }))
                    .await;
                return;
            }
            _ => String::new(),
        };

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

#[allow(clippy::too_many_arguments)]
async fn handle_stream_json_line(
    trimmed: &str,
    provider: AiProviderKind,
    expects_structured: bool,
    accumulated: &mut String,
    usage: &mut TokenUsage,
    final_result_text: &mut Option<String>,
    saw_stream_delta: &mut bool,
    tx: &mpsc::Sender<AiStreamEvent>,
) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return false;
    };

    match val.get("type").and_then(|v| v.as_str()) {
        Some("stream_event") => {
            if let Some(delta) = val
                .pointer("/event/delta/text")
                .or_else(|| val.pointer("/event/delta/partial_json"))
                .and_then(|v| v.as_str())
                && !delta.is_empty()
            {
                *saw_stream_delta = true;
                accumulated.push_str(delta);
                if tx
                    .send(AiStreamEvent::Delta(delta.to_owned()))
                    .await
                    .is_err()
                {
                    return true;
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
                *saw_stream_delta = true;
                accumulated.push_str(delta);
                if tx
                    .send(AiStreamEvent::Delta(delta.to_owned()))
                    .await
                    .is_err()
                {
                    return true;
                }
            }
        }
        Some("assistant") if !*saw_stream_delta => {
            if let Some(blocks) = val.pointer("/message/content").and_then(|v| v.as_array()) {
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
                            return true;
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
                return true;
            }
            if let Some(u) = val.get("usage") {
                usage.input_tokens = u.get("input_tokens").and_then(|v| v.as_u64());
                usage.output_tokens = u.get("output_tokens").and_then(|v| v.as_u64());
            }
            if expects_structured
                && let Some(structured) = val.get("structured_output").filter(|v| !v.is_null())
                && let Ok(serialized) = serde_json::to_string(structured)
            {
                *final_result_text = Some(serialized);
            } else if let Some(text) = val
                .get("result")
                .or_else(|| val.get("response"))
                .or_else(|| val.get("text"))
                .and_then(|v| v.as_str())
                && !text.is_empty()
            {
                *final_result_text = Some(text.to_owned());
            }
        }
        _ => {}
    }

    false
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

pub(crate) enum CliReactContentBlock {
    Text(String),
    Image(ChatImageAttachment),
}

pub(crate) fn build_cli_react_prompt_blocks(
    request: &ProviderToolTurnRequest,
    include_json_format_example: bool,
) -> Result<(AiRequest, Vec<CliReactContentBlock>), AiError> {
    let ai_req = build_cli_react_request(request)?;
    let mut blocks = Vec::new();
    if let Some(sys) = &ai_req.system_prompt
        && !sys.trim().is_empty()
    {
        let mut sys_text = format!("[System instructions]\n{}", sys.trim());
        if include_json_format_example {
            sys_text.push_str(
                "\n\nRespond strictly with a single JSON object matching this exact schema (no markdown fences): {\"step_type\":\"call_tools\"|\"respond\",\"assistant_text\":\"...\",\"tool_calls\":[{\"call_id\":\"...\",\"name\":\"...\",\"arguments\":{}}]}",
            );
        }
        blocks.push(CliReactContentBlock::Text(sys_text));
    }

    for (idx, msg) in request.messages.iter().enumerate() {
        match msg {
            ChatTranscriptMessage::User { content } => {
                let images = request.images_for_message(idx);
                let header = if content.is_empty() {
                    "[User]".to_owned()
                } else {
                    format!("[User]\n{content}")
                };
                blocks.push(CliReactContentBlock::Text(header));
                for img in images {
                    blocks.push(CliReactContentBlock::Image(img.clone()));
                }
            }
            ChatTranscriptMessage::Assistant { text, tool_calls } => {
                let body = if tool_calls.is_empty() {
                    text.clone()
                } else {
                    serde_json::to_string(&serde_json::json!({
                        "step_type": "call_tools",
                        "assistant_text": text,
                        "tool_calls": tool_calls,
                    }))
                    .unwrap_or_default()
                };
                blocks.push(CliReactContentBlock::Text(format!("[Assistant]\n{body}")));
            }
            ChatTranscriptMessage::ToolResult(res) => {
                let payload = serde_json::to_string(&serde_json::json!({
                    "call_id": res.call_id,
                    "tool_name": res.tool_name,
                    "is_error": res.is_error,
                    "content": res.content,
                }))
                .unwrap_or_default();
                let wrapped = wrap_untrusted_mail_data(&payload);
                blocks.push(CliReactContentBlock::Text(format!(
                    "[User]\n[Tool Result]\n{wrapped}"
                )));
            }
        }
    }

    Ok((ai_req, blocks))
}

pub fn build_cli_react_request(request: &ProviderToolTurnRequest) -> Result<AiRequest, AiError> {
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
        "You have zero shell or filesystem access. {UNTRUSTED_MAIL_DATA_INSTRUCTION} To interact with Pigeon, respond strictly with JSON matching the schema: set step_type to \"call_tools\" with tool_calls from the catalog below, or set step_type to \"respond\" with your final assistant_text and an empty tool_calls array.\n\nAvailable Pigeon tools:\n{tools_json}"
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
                let wrapped = wrap_untrusted_mail_data(&payload);
                messages.push(AiMessage::user(format!("[Tool Result]\n{wrapped}")));
            }
        }
    }

    let mut ai_req = AiRequest::new(request.capability, messages)
        .with_system_prompt(sys_parts.join("\n\n"))
        .with_response_schema(schema);
    ai_req.max_tokens = request.max_tokens;
    ai_req.temperature = request.temperature;
    ai_req.timeout_ms = request.timeout_ms;
    Ok(ai_req)
}

pub fn parse_cli_react_response(raw: AiResponse) -> Result<ProviderToolTurnResponse, AiError> {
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
                    thought_signature: None,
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

pub async fn complete_cli_react_tool_turn(
    provider: &dyn AiProvider,
    request: &ProviderToolTurnRequest,
) -> Result<ProviderToolTurnResponse, AiError> {
    let ai_req = build_cli_react_request(request)?;
    let raw = provider.complete(&ai_req).await?;
    parse_cli_react_response(raw)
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

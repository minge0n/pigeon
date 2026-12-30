#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

use pigeon_ai::{AiCapability, AiError, AiMessage, AiProvider, AiRequest, ClaudeAgentCliProvider};
#[cfg(unix)]
use pigeon_ai::{
    AiProviderConfig, AiProviderKind, AiRuntime, AiSettings, AiStreamEvent, JsonSchemaSpec,
    NoCredentials,
};
#[cfg(unix)]
use serde::Deserialize;
#[cfg(unix)]
use tempfile::TempDir;

#[cfg(unix)]
fn write_mock_cli(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join(name);
    let script = format!("#!/bin/sh\nset -eu\n{body}\n");
    std::fs::write(&path, script).expect("write mock script");
    let mut perms = std::fs::metadata(&path).expect("metadata").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).expect("chmod +x");
    path
}

#[cfg(unix)]
#[tokio::test]
async fn claude_cli_sandboxes_tools_uses_stdin_empty_cwd_and_supports_json_schema() {
    let dir = TempDir::new().expect("tempdir");
    let args_log = dir.path().join("args.log");
    let stdin_log = dir.path().join("stdin.log");
    let cwd_log = dir.path().join("cwd.log");

    let script = write_mock_cli(
        dir.path(),
        "mock-claude",
        &format!(
            r#"
pwd > "{cwd}"
for a in "$@"; do
    printf '%s\n' "$a" >> "{args}"
done
cat > "{stdin}"
if printf '%s\n' "$@" | grep -q -- '--json-schema'; then
    printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"","structured_output":{{"title":"Standup"}},"usage":{{"input_tokens":15,"output_tokens":6}}}}'
else
    printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"Sandboxed OK","usage":{{"input_tokens":10,"output_tokens":3}}}}'
fi
"#,
            cwd = cwd_log.display(),
            args = args_log.display(),
            stdin = stdin_log.display(),
        ),
    );

    let provider = ClaudeAgentCliProvider::new(
        Some(script.clone()),
        Some("claude-sonnet-4-5".to_owned()),
        15,
    );
    let secret_email = "CONFIDENTIAL_EMAIL_BODY_NEVER_IN_ARGV";
    let req = AiRequest::new(
        AiCapability::ThreadSummary,
        vec![AiMessage::user(secret_email)],
    )
    .with_system_prompt("Summarize faithfully");

    let resp = provider.complete(&req).await.expect("complete succeeds");
    assert_eq!(resp.text, "Sandboxed OK");
    assert_eq!(resp.usage.input_tokens, Some(10));
    assert_eq!(resp.usage.output_tokens, Some(3));

    let recorded_args = std::fs::read_to_string(&args_log).expect("read args");
    let arg_lines: Vec<&str> = recorded_args.lines().collect();
    assert!(arg_lines.contains(&"-p"));
    assert!(arg_lines.contains(&"--no-session-persistence"));
    assert!(arg_lines.contains(&"--strict-mcp-config"));
    assert!(arg_lines.contains(&"--disable-slash-commands"));
    assert!(arg_lines.contains(&"--no-chrome"));
    let tools_pos = arg_lines
        .iter()
        .position(|a| *a == "--tools")
        .expect("--tools flag must be present");
    assert_eq!(arg_lines.get(tools_pos + 1), Some(&""));
    let setting_sources_pos = arg_lines
        .iter()
        .position(|a| *a == "--setting-sources")
        .expect("--setting-sources flag must be present");
    assert_eq!(arg_lines.get(setting_sources_pos + 1), Some(&""));
    assert!(!recorded_args.contains(secret_email));

    let recorded_stdin = std::fs::read_to_string(&stdin_log).expect("read stdin");
    assert!(recorded_stdin.contains(secret_email));

    let recorded_cwd = std::fs::read_to_string(&cwd_log).expect("read cwd");
    let cwd_path = PathBuf::from(recorded_cwd.trim());
    assert_ne!(cwd_path, std::env::current_dir().expect("current dir"));

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct Event {
        title: String,
    }
    let settings = AiSettings {
        enabled: true,
        provider: AiProviderConfig::ClaudeAgentCli {
            binary_path: Some(script),
            model: None,
            timeout_secs: 15,
        },
        ..Default::default()
    };
    let runtime = AiRuntime::new(settings, Arc::new(NoCredentials));
    let schema_req = AiRequest::new(
        AiCapability::EventExtraction,
        vec![AiMessage::user("Standup at 10am")],
    )
    .with_response_schema(JsonSchemaSpec::new(
        "event",
        serde_json::json!({"type": "object", "properties": {"title": {"type": "string"}}}),
    ));
    let structured = runtime
        .complete_structured::<Event>(&schema_req)
        .await
        .expect("structured cli response parses");
    assert_eq!(
        structured.value,
        Event {
            title: "Standup".to_owned()
        }
    );
}

#[cfg(unix)]
#[tokio::test]
async fn claude_cli_streams_ndjson_and_kills_child_on_stream_drop() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("child.pid");

    let stream_script = write_mock_cli(
        dir.path(),
        "mock-claude-stream",
        r#"
cat >/dev/null
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Part 1 "}}}'
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Part 2"}}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"Part 1 Part 2","usage":{"input_tokens":5,"output_tokens":4}}'
"#,
    );

    let provider = ClaudeAgentCliProvider::new(Some(stream_script), None, 15);
    let req = AiRequest::new(AiCapability::ComposeAssist, vec![AiMessage::user("draft")]);
    let mut stream = provider.stream(&req).await.expect("stream starts");
    let mut deltas = String::new();
    let mut done = None;
    while let Some(ev) = stream.recv().await {
        match ev {
            AiStreamEvent::Delta(d) => deltas.push_str(&d),
            AiStreamEvent::Done(r) => done = Some(r),
            AiStreamEvent::Error(e) => panic!("unexpected stream error: {e}"),
        }
    }
    assert_eq!(deltas, "Part 1 Part 2");
    assert_eq!(done.expect("Done emitted").text, "Part 1 Part 2");

    let hanging_script = write_mock_cli(
        dir.path(),
        "mock-claude-hang",
        &format!(
            r#"
cat >/dev/null
printf '%s\n' "$$" > "{pid}"
printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"start"}}}}}}'
exec sleep 30
"#,
            pid = pid_file.display()
        ),
    );

    let hang_provider = ClaudeAgentCliProvider::new(Some(hanging_script), None, 30);
    let mut hang_stream = hang_provider
        .stream(&req)
        .await
        .expect("hang stream starts");
    let first = hang_stream.recv().await.expect("first delta arrives");
    assert!(matches!(first, AiStreamEvent::Delta(ref d) if d == "start"));

    let child_pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("pid written")
        .trim()
        .parse()
        .expect("valid pid");

    drop(hang_stream);

    let mut exited = false;
    for _ in 0..40 {
        let status = std::process::Command::new("kill")
            .args(["-0", &child_pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("check pid");
        if !status.success() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        exited,
        "child process {child_pid} should be killed on stream drop"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn claude_cli_probe_checks_auth_without_running_login_and_disabled_runtime_never_spawns() {
    let dir = TempDir::new().expect("tempdir");
    let marker = dir.path().join("invoked.marker");
    let auth_args = dir.path().join("auth_args.log");

    let script = write_mock_cli(
        dir.path(),
        "mock-claude-auth",
        &format!(
            r#"
touch "{marker}"
printf '%s\n' "$*" >> "{auth_args}"
if [ "${{1:-}}" = "auth" ] && [ "${{2:-}}" = "status" ]; then
    printf '%s\n' '{{"loggedIn":false,"authMethod":"none"}}'
    exit 1
fi
cat >/dev/null
printf '%s\n' 'Not logged in. Please run claude auth login.' >&2
exit 1
"#,
            marker = marker.display(),
            auth_args = auth_args.display(),
        ),
    );

    let disabled_settings = AiSettings {
        enabled: false,
        provider: AiProviderConfig::ClaudeAgentCli {
            binary_path: Some(script.clone()),
            model: None,
            timeout_secs: 10,
        },
        ..Default::default()
    };
    let disabled_runtime = AiRuntime::new(disabled_settings, Arc::new(NoCredentials));
    let req = AiRequest::new(AiCapability::ThreadSummary, vec![AiMessage::user("hi")]);
    assert!(matches!(
        disabled_runtime.complete(&req).await,
        Err(AiError::Disabled)
    ));
    assert!(!marker.exists(), "disabled runtime must never spawn CLI");

    let provider = ClaudeAgentCliProvider::new(Some(script), None, 10);
    let availability = provider.probe().await.expect("probe returns availability");
    assert!(availability.available);
    assert!(!availability.authenticated);

    let logged_args = std::fs::read_to_string(&auth_args).expect("read auth args");
    assert!(!logged_args.contains("login"));

    let err = provider
        .complete(&req)
        .await
        .expect_err("unauthenticated fails");
    assert!(matches!(
        err,
        AiError::AuthRequired {
            provider: AiProviderKind::ClaudeAgentCli,
            ..
        }
    ));
}

#[tokio::test]
async fn claude_cli_reports_missing_binary_cleanly() {
    let missing = PathBuf::from("/nonexistent-pigeon-ai-dir/claude-does-not-exist");
    let provider = ClaudeAgentCliProvider::new(Some(missing), None, 5);
    let req = AiRequest::new(AiCapability::ThreadSummary, vec![AiMessage::user("hi")]);
    assert!(matches!(
        provider.complete(&req).await,
        Err(AiError::CliNotFound { .. })
    ));

    let availability = provider.probe().await.expect("probe returns unavailable");
    assert!(!availability.available);
    assert!(!availability.authenticated);
}

#[cfg(unix)]
#[tokio::test]
async fn claude_cli_handles_broken_pipe_auth_failure_stdin_timeout_and_output_cap() {
    let dir = TempDir::new().expect("tempdir");

    let early_exit_script = write_mock_cli(
        dir.path(),
        "mock-claude-early-exit",
        r#"
printf '%s\n' 'Not logged in. Please run claude auth login.' >&2
exit 1
"#,
    );
    let large_prompt = "x".repeat(256 * 1024);
    let early_provider = ClaudeAgentCliProvider::new(Some(early_exit_script), None, 5);
    let req = AiRequest::new(
        AiCapability::ThreadSummary,
        vec![AiMessage::user(&large_prompt)],
    );
    let err = early_provider
        .complete(&req)
        .await
        .expect_err("early exit unauthenticated must fail");
    assert!(
        matches!(
            err,
            AiError::AuthRequired {
                provider: AiProviderKind::ClaudeAgentCli,
                ..
            }
        ),
        "expected AuthRequired, got {err:?}"
    );

    let hung_stdin_script = write_mock_cli(
        dir.path(),
        "mock-claude-hung-stdin",
        r#"
exec sleep 30
"#,
    );
    let hung_provider = ClaudeAgentCliProvider::new(Some(hung_stdin_script), None, 1);
    let hung_req = AiRequest::new(
        AiCapability::ThreadSummary,
        vec![AiMessage::user(&large_prompt)],
    )
    .with_timeout_ms(200);
    let timeout_err = hung_provider
        .complete(&hung_req)
        .await
        .expect_err("hung stdin child must time out");
    assert!(
        matches!(
            timeout_err,
            AiError::Timeout {
                provider: AiProviderKind::ClaudeAgentCli
            }
        ),
        "expected Timeout, got {timeout_err:?}"
    );

    let runaway_script = write_mock_cli(
        dir.path(),
        "mock-claude-runaway-output",
        r#"
cat >/dev/null
dd if=/dev/zero bs=1048576 count=6 2>/dev/null | tr '\0' 'a'
"#,
    );
    let runaway_provider = ClaudeAgentCliProvider::new(Some(runaway_script), None, 10);
    let small_req = AiRequest::new(AiCapability::ThreadSummary, vec![AiMessage::user("hi")]);
    let cap_err = runaway_provider
        .complete(&small_req)
        .await
        .expect_err("runaway output exceeding 4 MiB must fail");
    assert!(
        matches!(cap_err, AiError::Subprocess { ref detail } if detail.contains("exceeded")),
        "expected output cap Subprocess error, got {cap_err:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn claude_cli_stream_enforces_overall_timeout_and_kills_hung_subprocess() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("stream_timeout.pid");
    let script = write_mock_cli(
        dir.path(),
        "mock-claude-stream-hang",
        &format!(
            r#"
printf '%s\n' "$$" > "{pid}"
printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"partial"}}}}}}'
cat >/dev/null
exec sleep 30
"#,
            pid = pid_file.display()
        ),
    );

    let provider = ClaudeAgentCliProvider::new(Some(script), None, 30);
    let req = AiRequest::new(AiCapability::ComposeAssist, vec![AiMessage::user("hi")])
        .with_timeout_ms(750);
    let mut stream = provider.stream(&req).await.expect("stream starts");

    let first = stream.recv().await.expect("partial delta");
    assert!(matches!(first, AiStreamEvent::Delta(ref d) if d == "partial"));

    let next = tokio::time::timeout(Duration::from_secs(5), stream.recv())
        .await
        .expect("stream must time out before test deadline")
        .expect("timeout error event");
    assert!(
        matches!(
            next,
            AiStreamEvent::Error(AiError::Timeout {
                provider: AiProviderKind::ClaudeAgentCli
            })
        ),
        "expected Timeout event, got {next:?}"
    );

    let child_pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("pid written")
        .trim()
        .parse()
        .expect("valid pid");
    let mut exited = false;
    for _ in 0..40 {
        let status = std::process::Command::new("kill")
            .args(["-0", &child_pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("check pid");
        if !status.success() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        exited,
        "timed-out streaming child {child_pid} must be killed"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn claude_cli_probe_timeout_kills_and_reaps_child_process_tree() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("probe_grandchild.pid");
    let script = write_mock_cli(
        dir.path(),
        "mock-claude-probe-hang",
        &format!(
            r#"
sleep 30 &
GRANDCHILD=$!
printf '%s\n' "$GRANDCHILD" > "{pid}"
wait "$GRANDCHILD"
"#,
            pid = pid_file.display()
        ),
    );

    let provider = ClaudeAgentCliProvider::new(Some(script), None, 30)
        .with_probe_timeout(Duration::from_millis(1_200));
    let avail = provider.probe().await.expect("probe returns availability");
    assert!(avail.available);
    assert!(!avail.authenticated);
    assert!(
        avail
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("timed out")),
        "expected timeout detail, got {:?}",
        avail.detail
    );

    let grandchild_pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("probe grandchild pid written")
        .trim()
        .parse()
        .expect("valid pid");
    let mut exited = false;
    for _ in 0..40 {
        let status = std::process::Command::new("/bin/kill")
            .args(["-0", &grandchild_pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("check pid");
        if !status.success() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        exited,
        "timed-out claude probe child tree {grandchild_pid} must be killed and reaped"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn claude_cli_lists_models_via_sandboxed_stream_json_initialize_without_static_fallback() {
    let dir = TempDir::new().expect("tempdir");
    let args_log = dir.path().join("list_args.log");
    let stdin_log = dir.path().join("list_stdin.log");

    let script = write_mock_cli(
        dir.path(),
        "mock-claude-models",
        &format!(
            r#"
for a in "$@"; do
    printf '%s\n' "$a" >> "{args}"
done
cat > "{stdin}"
printf '%s\n' '{{"type":"control_response","response":{{"subtype":"success","request_id":"1","response":{{"models":[{{"value":"default","resolvedModel":"claude-opus-5-6","displayName":"Default (recommended)"}},{{"value":"opus","resolvedModel":"claude-opus-5-6","displayName":"Opus"}},{{"value":"fable","resolvedModel":"claude-fable-5-2","displayName":"Fable"}},{{"value":"sonnet","resolvedModel":"claude-sonnet-5-6","displayName":"Sonnet"}},{{"value":"haiku","resolvedModel":"claude-haiku-5-5","displayName":"Haiku"}}]}}}}}}'
"#,
            args = args_log.display(),
            stdin = stdin_log.display(),
        ),
    );

    let provider = ClaudeAgentCliProvider::new(Some(script), None, 15);
    let models = provider.list_models().await.expect("list models succeeds");
    let got: Vec<(&str, Option<&str>)> = models
        .iter()
        .map(|m| (m.id.as_str(), m.display_name.as_deref()))
        .collect();
    assert_eq!(
        got,
        vec![
            ("claude-opus-5-6", Some("Opus")),
            ("claude-fable-5-2", Some("Fable")),
            ("claude-sonnet-5-6", Some("Sonnet")),
            ("claude-haiku-5-5", Some("Haiku")),
        ]
    );

    let args = std::fs::read_to_string(&args_log).expect("read list args");
    let arg_lines: Vec<&str> = args.lines().collect();
    assert!(arg_lines.contains(&"-p"));
    assert!(arg_lines.contains(&"--no-session-persistence"));
    assert!(arg_lines.contains(&"--strict-mcp-config"));
    assert!(arg_lines.contains(&"--disable-slash-commands"));
    assert!(arg_lines.contains(&"--no-chrome"));
    let in_pos = arg_lines
        .iter()
        .position(|a| *a == "--input-format")
        .expect("--input-format");
    assert_eq!(arg_lines.get(in_pos + 1), Some(&"stream-json"));
    let out_pos = arg_lines
        .iter()
        .position(|a| *a == "--output-format")
        .expect("--output-format");
    assert_eq!(arg_lines.get(out_pos + 1), Some(&"stream-json"));

    let stdin_payload = std::fs::read_to_string(&stdin_log).expect("read list stdin");
    assert!(
        stdin_payload.contains("\"subtype\":\"initialize\""),
        "expected initialize control_request on stdin, got: {stdin_payload}"
    );

    let unauth_script = write_mock_cli(
        dir.path(),
        "mock-claude-unauth-models",
        r#"
cat >/dev/null
printf '%s\n' 'Not logged in. Please run claude auth login.' >&2
exit 1
"#,
    );
    let unauth_provider = ClaudeAgentCliProvider::new(Some(unauth_script), None, 15);
    let err = unauth_provider
        .list_models()
        .await
        .expect_err("unauthenticated list_models must error rather than return static defaults");
    assert!(matches!(
        err,
        AiError::AuthRequired {
            provider: AiProviderKind::ClaudeAgentCli,
            ..
        }
    ));

    let helper_pid_file = dir.path().join("claude_list_helper.pid");
    let helper_script = write_mock_cli(
        dir.path(),
        "mock-claude-helper-list",
        &format!(
            r#"
cat >/dev/null
sleep 30 >/dev/null 2>&1 </dev/null &
printf '%s\n' "$!" > "{pid}"
printf '%s\n' '{{"type":"control_response","response":{{"subtype":"success","response":{{"models":[{{"value":"opus"}}]}}}}}}'
"#,
            pid = helper_pid_file.display()
        ),
    );
    let helper_provider = ClaudeAgentCliProvider::new(Some(helper_script), None, 10);
    assert_eq!(
        helper_provider
            .list_models()
            .await
            .expect("list with helper")
            .len(),
        1
    );
    let helper_pid = std::fs::read_to_string(&helper_pid_file)
        .expect("helper pid")
        .trim()
        .to_owned();
    let mut exited = false;
    for _ in 0..40 {
        let alive = std::process::Command::new("/bin/kill")
            .args(["-0", &helper_pid])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("kill -0")
            .success();
        if !alive {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        exited,
        "list_models background helper {helper_pid} must be terminated on completion"
    );
}

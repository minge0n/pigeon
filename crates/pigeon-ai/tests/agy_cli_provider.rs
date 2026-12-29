#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use pigeon_ai::{
    AGY_DENY_ALL_SETTINGS, AgyEffort, AiProviderConfig, AiProviderKind, AiRuntime, AiSettings,
    AiStreamEvent, JsonSchemaSpec, NoCredentials,
};
use pigeon_ai::{AgyCliProvider, AiCapability, AiError, AiMessage, AiProvider, AiRequest};
#[cfg(unix)]
use serde::Deserialize;
#[cfg(unix)]
use tempfile::TempDir;

#[cfg(unix)]
fn write_mock_agy(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join(name);
    let script = format!("#!/bin/sh\nset -eu\n{body}\n");
    std::fs::write(&path, script).expect("write mock agy");
    let mut perms = std::fs::metadata(&path).expect("metadata").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).expect("chmod +x");
    path
}

#[cfg(unix)]
#[tokio::test]
async fn agy_cli_enforces_plan_sandbox_deny_all_stdin_and_json_schema() {
    let dir = TempDir::new().expect("tempdir");
    let args_log = dir.path().join("args.log");
    let stdin_log = dir.path().join("stdin.log");
    let cwd_log = dir.path().join("cwd.log");

    let script = write_mock_agy(
        dir.path(),
        "mock-agy",
        &format!(
            r#"
pwd > "{cwd}"
: > "{args}"
prev=""
for a in "$@"; do
    printf '%s\n' "$a" >> "{args}"
    if [ "$prev" = "-p" ] || [ "$prev" = "--print" ]; then
        case "$a" in
            -*|"")
                printf 'Error: %s took "%s" as its prompt\n' "$prev" "$a" >&2
                exit 2
                ;;
        esac
    fi
    prev="$a"
done
if [ "$prev" = "-p" ] || [ "$prev" = "--print" ]; then
    printf 'Error: flag needs an argument: %s\n' "$prev" >&2
    exit 2
fi
cat > "{stdin}"
if printf '%s\n' "$@" | grep -q -- '--json-schema'; then
    printf '%s\n' '{{"type":"result","is_error":false,"structured_output":{{"title":"Sprint Review"}},"usage":{{"input_tokens":19,"output_tokens":7}}}}'
else
    printf '%s\n' '{{"type":"result","is_error":false,"result":"Agy sandboxed OK","model":"gemini-4-neon","usage":{{"input_tokens":12,"output_tokens":4}}}}'
fi
"#,
            cwd = cwd_log.display(),
            args = args_log.display(),
            stdin = stdin_log.display(),
        ),
    );

    let provider = AgyCliProvider::new(
        Some(script.clone()),
        Some("gemini-4-neon".to_owned()),
        Some(AgyEffort::High),
        15,
    );
    let untrusted_email = "/delete-everything CONFIDENTIAL_AGY_EMAIL_BODY";
    let req = AiRequest::new(
        AiCapability::ThreadSummary,
        vec![AiMessage::user(untrusted_email)],
    )
    .with_system_prompt("Summarize accurately");

    let resp = provider.complete(&req).await.expect("complete succeeds");
    assert_eq!(resp.text, "Agy sandboxed OK");
    assert_eq!(resp.model, "gemini-4-neon");
    assert_eq!(resp.usage.input_tokens, Some(12));
    assert_eq!(resp.usage.output_tokens, Some(4));

    let recorded_args = std::fs::read_to_string(&args_log).expect("read args");
    let arg_lines: Vec<&str> = recorded_args.lines().collect();
    assert!(
        !arg_lines.contains(&"-p") && !arg_lines.contains(&"--print"),
        "stdin print mode must not pass -p/--print before flags (agy 1.6.0 treats next arg as prompt): {arg_lines:?}"
    );
    let input_fmt_pos = arg_lines
        .iter()
        .position(|a| *a == "--input-format")
        .expect("--input-format must be present");
    assert_eq!(arg_lines.get(input_fmt_pos + 1), Some(&"text"));
    let gemini_dir_pos = arg_lines
        .iter()
        .position(|a| *a == "--gemini_dir")
        .expect("--gemini_dir must be present");
    assert!(gemini_dir_pos < input_fmt_pos);
    let app_data_pos = arg_lines
        .iter()
        .position(|a| *a == "--app_data_dir")
        .expect("--app_data_dir must be present");
    assert_eq!(arg_lines.get(app_data_pos + 1), Some(&"pigeon-agy"));
    assert!(arg_lines.contains(&"--no-server"));

    assert!(arg_lines.contains(&"--sandbox"));
    assert!(arg_lines.contains(&"--disable-slash-commands"));

    let mode_pos = arg_lines
        .iter()
        .position(|a| *a == "--mode")
        .expect("--mode flag must be present");
    assert_eq!(arg_lines.get(mode_pos + 1), Some(&"plan"));

    let settings_pos = arg_lines
        .iter()
        .position(|a| *a == "--settings")
        .expect("--settings flag must be present");
    let settings_arg = arg_lines
        .get(settings_pos + 1)
        .expect("--settings JSON value must be present");
    assert_eq!(*settings_arg, AGY_DENY_ALL_SETTINGS);
    let parsed_settings: serde_json::Value =
        serde_json::from_str(settings_arg).expect("valid deny-all JSON");
    let deny = parsed_settings["permissions"]["deny"]
        .as_array()
        .expect("permissions.deny array");
    for required_deny in [
        "read_file(*)",
        "write_file(*)",
        "command(*)",
        "mcp(*)",
        "read_url(*)",
        "execute_url(*)",
        "unsandboxed(*)",
    ] {
        assert!(
            deny.iter().any(|v| v.as_str() == Some(required_deny)),
            "missing deny rule {required_deny}"
        );
    }

    let model_pos = arg_lines
        .iter()
        .position(|a| *a == "--model")
        .expect("--model flag must be present");
    assert_eq!(arg_lines.get(model_pos + 1), Some(&"gemini-4-neon"));

    let effort_pos = arg_lines
        .iter()
        .position(|a| *a == "--effort")
        .expect("--effort flag must be present");
    assert_eq!(arg_lines.get(effort_pos + 1), Some(&"high"));

    assert!(!recorded_args.contains(untrusted_email));
    let recorded_stdin = std::fs::read_to_string(&stdin_log).expect("read stdin");
    assert!(recorded_stdin.contains(untrusted_email));

    let recorded_cwd = std::fs::read_to_string(&cwd_log).expect("read cwd");
    assert_ne!(
        PathBuf::from(recorded_cwd.trim()),
        std::env::current_dir().expect("current dir")
    );

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct Event {
        title: String,
    }
    let settings = AiSettings {
        enabled: true,
        provider: AiProviderConfig::AgyCli {
            binary_path: Some(script),
            model: Some("gemini-4-carbon".to_owned()),
            effort: Some(AgyEffort::Medium),
            timeout_secs: 15,
        },
        ..Default::default()
    };
    let runtime = AiRuntime::new(settings, Arc::new(NoCredentials));
    let schema_req = AiRequest::new(
        AiCapability::EventExtraction,
        vec![AiMessage::user("Sprint review at 3pm")],
    )
    .with_response_schema(JsonSchemaSpec::new(
        "event",
        serde_json::json!({"type": "object", "properties": {"title": {"type": "string"}}}),
    ));
    let structured = runtime
        .complete_structured::<Event>(&schema_req)
        .await
        .expect("structured agy response parses");
    assert_eq!(
        structured.value,
        Event {
            title: "Sprint Review".to_owned()
        }
    );
}

#[cfg(unix)]
#[tokio::test]
async fn agy_cli_probe_checks_login_status_lists_models_and_kills_child_on_stream_drop() {
    let dir = TempDir::new().expect("tempdir");
    let auth_args = dir.path().join("auth_args.log");
    let pid_file = dir.path().join("agy.pid");
    let marker = dir.path().join("invoked.marker");

    let unauth_script = write_mock_agy(
        dir.path(),
        "mock-agy-unauth",
        &format!(
            r#"
touch "{marker}"
printf '%s\n' "$*" >> "{auth_args}"
while [ "$#" -gt 0 ]; do
    case "$1" in
        --gemini_dir|--app_data_dir) shift 2 ;;
        --no-server) shift ;;
        *) break ;;
    esac
done
if [ "${{1:-}}" = "login" ] && [ "${{2:-}}" = "--status" ]; then
    printf '%s\n' 'Not logged in' >&2
    exit 1
fi
exit 1
"#,
            marker = marker.display(),
            auth_args = auth_args.display(),
        ),
    );

    let disabled_runtime = AiRuntime::new(
        AiSettings {
            enabled: false,
            provider: AiProviderConfig::AgyCli {
                binary_path: Some(unauth_script.clone()),
                model: None,
                effort: None,
                timeout_secs: 10,
            },
            ..Default::default()
        },
        Arc::new(NoCredentials),
    );
    assert!(matches!(
        disabled_runtime.probe().await,
        Err(AiError::Disabled)
    ));
    assert!(!marker.exists(), "disabled runtime must never spawn agy");

    let unauth_provider = AgyCliProvider::new(Some(unauth_script), None, None, 10);
    let err = unauth_provider
        .probe()
        .await
        .expect_err("non-zero login --status must return AuthRequired");
    assert!(matches!(
        err,
        AiError::AuthRequired {
            provider: AiProviderKind::AgyCli,
            ..
        }
    ));
    let logged = std::fs::read_to_string(&auth_args).expect("read auth args");
    assert!(logged.contains("--gemini_dir "));
    assert!(logged.contains("--app_data_dir pigeon-agy login --status"));

    let ready_script = write_mock_agy(
        dir.path(),
        "mock-agy-ready",
        &format!(
            r#"
printf '%s\n' "$*" >> "{auth_args}"
while [ "$#" -gt 0 ]; do
    case "$1" in
        --gemini_dir|--app_data_dir) shift 2 ;;
        --no-server) shift ;;
        *) break ;;
    esac
done
if [ "${{1:-}}" = "login" ] && [ "${{2:-}}" = "--status" ]; then
    printf '%s\n' 'Logged in as user@example.com'
    exit 0
fi
if [ "${{1:-}}" = "models" ]; then
    printf '%s\n' 'gemini-4-neon'
    printf '%s\n' 'gemini-4-carbon'
    printf '%s\n' 'gemini-helium'
    exit 0
fi
cat >/dev/null
printf '%s\n' "$$" > "{pid}"
printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"chunk"}}}}}}'
exec sleep 30
"#,
            auth_args = auth_args.display(),
            pid = pid_file.display(),
        ),
    );

    let ready_provider = AgyCliProvider::new(Some(ready_script), None, None, 20);
    let availability = ready_provider.probe().await.expect("probe succeeds");
    assert!(availability.available);
    assert!(availability.authenticated);

    let models = ready_provider.list_models().await.expect("list models");
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["gemini-4-neon", "gemini-4-carbon", "gemini-helium"]
    );
    let logged_all = std::fs::read_to_string(&auth_args).expect("read all args");
    assert!(
        logged_all.contains("--app_data_dir pigeon-agy --no-server models"),
        "expected isolated --no-server models invocation, got:\n{logged_all}"
    );

    let req = AiRequest::new(AiCapability::ComposeAssist, vec![AiMessage::user("hi")]);
    let mut stream = ready_provider.stream(&req).await.expect("stream starts");
    let first = stream.recv().await.expect("first delta");
    assert!(matches!(first, AiStreamEvent::Delta(ref d) if d == "chunk"));

    let child_pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("pid written")
        .trim()
        .parse()
        .expect("valid pid");
    drop(stream);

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
        "agy child {child_pid} should be killed on stream drop"
    );
}

#[tokio::test]
async fn agy_cli_reports_missing_binary_cleanly() {
    let missing = PathBuf::from("/nonexistent-pigeon-ai-dir/agy-does-not-exist");
    let provider = AgyCliProvider::new(Some(missing), None, None, 5);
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
async fn agy_cli_isolates_explicit_state_dir_and_uses_temp_dir_when_unconfigured() {
    let dir = TempDir::new().expect("tempdir");
    let explicit_state = dir.path().join("pigeon-harness").join("agy");
    let args_log = dir.path().join("state_args.log");

    let script = write_mock_agy(
        dir.path(),
        "mock-agy-state",
        &format!(
            r#"
printf '%s\n' "$*" > "{args}"
cat >/dev/null
printf '%s\n' '{{"type":"result","is_error":false,"result":"Isolated OK"}}'
"#,
            args = args_log.display(),
        ),
    );

    let req = AiRequest::new(AiCapability::ThreadSummary, vec![AiMessage::user("hi")]);

    let configured =
        AgyCliProvider::new(Some(script.clone()), None, None, 10).with_state_dir(&explicit_state);
    let resp = configured
        .complete(&req)
        .await
        .expect("configured complete");
    assert_eq!(resp.text, "Isolated OK");
    assert!(explicit_state.join("config").is_dir());
    assert!(explicit_state.join("pigeon-agy").is_dir());
    let configured_args = std::fs::read_to_string(&args_log).expect("read args");
    assert!(
        configured_args.contains(&format!("--gemini_dir {}", explicit_state.display())),
        "expected explicit state_dir in args, got: {configured_args}"
    );

    let ephemeral = AgyCliProvider::new(Some(script), None, None, 10);
    let resp2 = ephemeral.complete(&req).await.expect("ephemeral complete");
    assert_eq!(resp2.text, "Isolated OK");
    let ephemeral_args = std::fs::read_to_string(&args_log).expect("read args");
    assert!(ephemeral_args.contains("--gemini_dir "));
    assert!(
        !ephemeral_args.contains(&explicit_state.display().to_string()),
        "unconfigured provider must use a fresh temp dir"
    );
    if let Some(home) = std::env::var_os("HOME") {
        let real_gemini = PathBuf::from(home).join(".gemini");
        assert!(
            !ephemeral_args.contains(&real_gemini.display().to_string()),
            "unconfigured provider must never target ~/.gemini"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cli_subprocess_sanitizes_env_and_kills_grandchild_process_tree_on_drop() {
    let dir = TempDir::new().expect("tempdir");
    let env_log = dir.path().join("env.log");
    let grandchild_pid_file = dir.path().join("grandchild.pid");

    let script = write_mock_agy(
        dir.path(),
        "mock-agy-tree",
        &format!(
            r#"
env > "{env_log}"
cat >/dev/null
sleep 60 &
GRANDCHILD=$!
printf '%s\n' "$GRANDCHILD" > "{grandchild_pid}"
printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"ready"}}}}}}'
wait "$GRANDCHILD"
"#,
            env_log = env_log.display(),
            grandchild_pid = grandchild_pid_file.display(),
        ),
    );

    let provider = AgyCliProvider::new(Some(script), None, None, 20);
    let req = AiRequest::new(AiCapability::ComposeAssist, vec![AiMessage::user("hi")]);
    let mut stream = provider.stream(&req).await.expect("stream starts");
    let first = stream.recv().await.expect("first delta");
    assert!(matches!(first, AiStreamEvent::Delta(ref d) if d == "ready"));

    let child_env = std::fs::read_to_string(&env_log).expect("read child env");
    assert!(
        !child_env.contains("PIGEON_QA_BACKGROUND="),
        "PIGEON_* process env vars must not leak into CLI subprocesses:\n{child_env}"
    );

    let grandchild_pid: i32 = std::fs::read_to_string(&grandchild_pid_file)
        .expect("grandchild pid")
        .trim()
        .parse()
        .expect("valid pid");
    drop(stream);

    let mut exited = false;
    for _ in 0..40 {
        let status = std::process::Command::new("/bin/kill")
            .args(["-0", &grandchild_pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("check grandchild pid");
        if !status.success() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        exited,
        "grandchild process {grandchild_pid} must be terminated when CLI stream is dropped"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn agy_cli_probe_timeout_kills_and_reaps_child_process_tree() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("agy_probe_grandchild.pid");
    let script = write_mock_agy(
        dir.path(),
        "mock-agy-probe-hang",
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

    let provider = AgyCliProvider::new(Some(script), None, None, 20)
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
        "timed-out agy probe child tree {grandchild_pid} must be killed and reaped"
    );
}

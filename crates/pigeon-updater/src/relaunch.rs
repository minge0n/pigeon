#[cfg(unix)]
use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

use crate::bundle::AppBundle;
use crate::error::{IoContext, UpdateError};

/// Two running copies would both resend mail that was in flight, so the new one starts only after
/// this process is gone. If this process never quits, the script gives up after 60 seconds.
#[cfg(unix)]
const LAUNCH_AFTER_EXIT: &str = r#"
pid=$1
shift
tries=0
while /bin/kill -0 "$pid" 2>/dev/null; do
    tries=$((tries + 1))
    [ "$tries" -le 600 ] || exit 1
    /bin/sleep 0.1
done
exec "$@"
"#;

#[cfg(windows)]
const WINDOWS_LAUNCH_AFTER_EXIT: &str = r#"
$pidToWait = [int]$env:PIGEON_RELAUNCH_PID
$exe = $env:PIGEON_RELAUNCH_EXE
for ($i = 0; $i -lt 600; $i++) {
    if (-not (Get-Process -Id $pidToWait -ErrorAction SilentlyContinue)) {
        Start-Process -FilePath $exe
        exit 0
    }
    Start-Sleep -Milliseconds 100
}
exit 1
"#;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;

/// Opens `app` as soon as this process quits. Call it right before quitting.
pub fn relaunch_installed_app(app: &AppBundle) -> Result<(), UpdateError> {
    #[cfg(target_os = "macos")]
    {
        launch_after_exit(
            std::process::id(),
            [
                OsStr::new("/usr/bin/open"),
                OsStr::new("-n"),
                app.path().as_os_str(),
            ],
        )
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        launch_after_exit(std::process::id(), [app.path().as_os_str()])
    }
    #[cfg(windows)]
    {
        Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                WINDOWS_LAUNCH_AFTER_EXIT,
            ])
            .env("PIGEON_RELAUNCH_PID", std::process::id().to_string())
            .env("PIGEON_RELAUNCH_EXE", app.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
            .spawn()
            .while_doing("could not schedule the relaunch")?;
        Ok(())
    }
}

#[cfg(unix)]
fn launch_after_exit<'a>(
    pid: u32,
    command: impl IntoIterator<Item = &'a OsStr>,
) -> Result<(), UpdateError> {
    Command::new("/bin/sh")
        .args(["-c", LAUNCH_AFTER_EXIT, "pigeon-relaunch"])
        .arg(pid.to_string())
        .args(command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .while_doing("could not schedule the relaunch")?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::*;

    fn wait_for(file: &Path, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if file.exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn the_new_app_opens_only_after_the_old_process_is_gone() {
        let folder = tempfile::tempdir().expect("folder");
        let opened = folder.path().join("opened app");
        let mut old_process = Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .expect("old process");

        launch_after_exit(
            old_process.id(),
            [OsStr::new("/usr/bin/touch"), opened.as_os_str()],
        )
        .expect("schedule");
        assert!(!wait_for(&opened, Duration::from_millis(400)));

        old_process.kill().expect("quit");
        old_process.wait().expect("reap");
        assert!(wait_for(&opened, Duration::from_secs(10)));
    }
}

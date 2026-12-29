use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;
use std::process::Output;

#[cfg(unix)]
use rustix::fs::{Access, access};
#[cfg(unix)]
use rustix::io::Errno;
#[cfg(unix)]
use rustix::process::{Pid, test_kill_process};
use semver::Version;
#[cfg(target_os = "macos")]
use serde::Deserialize;
#[cfg(target_os = "macos")]
use serde::de::DeserializeOwned;
use thiserror::Error;

use crate::error::{IoContext, UpdateError};
#[cfg(target_os = "macos")]
use crate::manifest::unmarked_max_schema_version;

pub(crate) const CODESIGN: &str = "/usr/bin/codesign";
#[cfg(target_os = "macos")]
const PLUTIL: &str = "/usr/bin/plutil";
#[cfg(target_os = "macos")]
const XATTR: &str = "/usr/bin/xattr";

/// Why this copy of Pigeon cannot replace itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum InstallBlocker {
    #[error("Pigeon is not running from an app bundle")]
    NotBundled,
    #[error("macOS runs this copy of Pigeon from a temporary, translocated folder")]
    AppTranslocated,
    #[error("the folder that holds Pigeon is read-only")]
    ReadOnlyLocation,
}

/// An app bundle on disk, such as `/Applications/Pigeon.app`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppBundle {
    path: PathBuf,
}

impl AppBundle {
    pub const EXECUTABLE_NAME: &str = "pigeon";

    pub(crate) fn at(path: PathBuf) -> Self {
        Self { path }
    }

    /// Walks from `Pigeon.app/Contents/MacOS/pigeon` up to `Pigeon.app` on macOS,
    /// or resolves the installed executable/AppImage path on Windows and Linux.
    pub fn containing(executable: &Path) -> Result<Self, InstallBlocker> {
        #[cfg(target_os = "macos")]
        {
            let executable =
                fs::canonicalize(executable).map_err(|_| InstallBlocker::NotBundled)?;
            let macos_dir = executable.parent();
            let contents_dir = macos_dir.and_then(Path::parent);
            let is_bundle_layout = macos_dir.and_then(Path::file_name) == Some(OsStr::new("MacOS"))
                && contents_dir.and_then(Path::file_name) == Some(OsStr::new("Contents"));
            contents_dir
                .and_then(Path::parent)
                .filter(|path| is_bundle_layout && path.extension() == Some(OsStr::new("app")))
                .map(|path| Self::at(path.to_path_buf()))
                .ok_or(InstallBlocker::NotBundled)
        }
        #[cfg(target_os = "windows")]
        {
            let executable =
                fs::canonicalize(executable).map_err(|_| InstallBlocker::NotBundled)?;
            let is_exe = executable.is_file()
                && executable
                    .extension()
                    .and_then(OsStr::to_str)
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
            if is_exe {
                Ok(Self::at(executable))
            } else {
                Err(InstallBlocker::NotBundled)
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let candidate = std::env::var_os("APPIMAGE")
                .map(PathBuf::from)
                .filter(|path| path.is_file())
                .unwrap_or_else(|| executable.to_path_buf());
            let resolved = fs::canonicalize(candidate).map_err(|_| InstallBlocker::NotBundled)?;
            if resolved.is_file() {
                Ok(Self::at(resolved))
            } else {
                Err(InstallBlocker::NotBundled)
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn executable(&self) -> PathBuf {
        #[cfg(target_os = "macos")]
        {
            self.path.join("Contents/MacOS").join(Self::EXECUTABLE_NAME)
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.path.clone()
        }
    }

    /// The folder that holds the app, and the app's own file name.
    pub(crate) fn location(&self) -> Result<(&Path, &str), UpdateError> {
        let folder = self.path.parent();
        let name = self.path.file_name().and_then(OsStr::to_str);
        folder.zip(name).ok_or_else(|| {
            UpdateError::InvalidBundle(format!("unusable app path {}", self.path.display()))
        })
    }

    pub fn install_blocker(&self) -> Option<InstallBlocker> {
        #[cfg(target_os = "macos")]
        if self
            .path
            .components()
            .any(|part| part.as_os_str() == "AppTranslocation")
        {
            return Some(InstallBlocker::AppTranslocated);
        }
        let can_replace = self.path.parent().is_some_and(folder_is_writable);
        (!can_replace).then_some(InstallBlocker::ReadOnlyLocation)
    }

    /// Reads the keys that `T` names from `Contents/Info.plist`.
    #[cfg(target_os = "macos")]
    pub(crate) fn info_plist<T: DeserializeOwned>(&self) -> Result<T, UpdateError> {
        let plist = self.path.join("Contents/Info.plist");
        let output = Command::new(PLUTIL)
            .args(["-convert", "json", "-o", "-", "--"])
            .arg(&plist)
            .output()
            .while_doing("could not run plutil")?;
        if !output.status.success() {
            return Err(UpdateError::InvalidBundle(format!(
                "unreadable Info.plist: {}",
                failure_text(&output)
            )));
        }
        serde_json::from_slice(&output.stdout)
            .map_err(|err| UpdateError::InvalidBundle(format!("unreadable Info.plist: {err}")))
    }

    pub fn version(&self) -> Result<Version, UpdateError> {
        #[cfg(target_os = "macos")]
        {
            let BundleRelease { version, .. } = self.info_plist()?;
            Version::parse(&version).map_err(|err| {
                UpdateError::InvalidBundle(format!("CFBundleShortVersionString {version:?}: {err}"))
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            Version::parse(env!("CARGO_PKG_VERSION"))
                .map_err(|err| UpdateError::InvalidBundle(format!("package version: {err}")))
        }
    }

    pub(crate) fn code_identity(&self, codesign: &Path) -> Result<CodeIdentity, UpdateError> {
        #[cfg(target_os = "macos")]
        {
            let output = Command::new(codesign)
                .args(["-dv", "--verbose=4"])
                .arg(&self.path)
                .output()
                .while_doing("could not run codesign")?;
            let details = String::from_utf8_lossy(&output.stderr);
            if output.status.success() {
                return Ok(CodeIdentity::parse(&details));
            }
            if details.contains("not signed at all") {
                return Ok(CodeIdentity::default());
            }
            Err(UpdateError::CodeSignature(failure_text(&output)))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = codesign;
            Ok(CodeIdentity::default())
        }
    }

    /// Checks the seal over every file in the bundle, nested code included.
    #[cfg(target_os = "macos")]
    fn verify_code_signature(&self, codesign: &Path) -> Result<(), UpdateError> {
        self.run_codesign_verify(codesign, &["--deep", "--strict"])
    }

    /// Checks that a certificate issued by Apple signed the bundle.
    #[cfg(target_os = "macos")]
    fn verify_signed_by_apple_developer(&self, codesign: &Path) -> Result<(), UpdateError> {
        self.run_codesign_verify(codesign, &["-R", "=anchor apple generic"])
    }

    /// Checks that an Apple certificate of `team_id` signed the bundle. `TeamIdentifier` alone is
    /// only text inside the signature.
    #[cfg(target_os = "macos")]
    fn verify_signed_by_team(&self, codesign: &Path, team_id: &str) -> Result<(), UpdateError> {
        let requirement =
            format!("=anchor apple generic and certificate leaf[subject.OU] = \"{team_id}\"");
        self.run_codesign_verify(codesign, &["-R", &requirement])
    }

    #[cfg(target_os = "macos")]
    fn run_codesign_verify(&self, codesign: &Path, options: &[&str]) -> Result<(), UpdateError> {
        let output = Command::new(codesign)
            .arg("--verify")
            .args(options)
            .arg(&self.path)
            .output()
            .while_doing("could not run codesign")?;
        if output.status.success() {
            return Ok(());
        }
        Err(UpdateError::CodeSignature(failure_text(&output)))
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn clear_quarantine(&self) -> Result<(), UpdateError> {
        let output = Command::new(XATTR)
            .args(["-dr", "com.apple.quarantine"])
            .arg(&self.path)
            .output()
            .while_doing("could not run xattr")?;
        if output.status.success() {
            return Ok(());
        }
        Err(UpdateError::InvalidBundle(format!(
            "could not clear quarantine: {}",
            failure_text(&output)
        )))
    }

    pub(crate) fn staging_prefix(&self) -> Result<String, UpdateError> {
        let (_, name) = self.location()?;
        Ok(format!(".{name}.update-{}-", std::process::id()))
    }

    pub(crate) fn backup_path(&self) -> Result<PathBuf, UpdateError> {
        let (folder, name) = self.location()?;
        Ok(folder.join(format!(".{name}.backup-{}", std::process::id())))
    }

    /// Deletes staged updates and backups that an earlier run of Pigeon could not delete itself.
    pub(crate) fn remove_leftovers(&self) -> Result<(), UpdateError> {
        let (folder, name) = self.location()?;
        let prefixes = [format!(".{name}.update-"), format!(".{name}.backup-")];
        for entry in fs::read_dir(folder).while_doing("could not list the app folder")? {
            let entry = entry.while_doing("could not list the app folder")?;
            let file_name = entry.file_name();
            let owner_pid = file_name.to_str().and_then(|file_name| {
                let rest = prefixes
                    .iter()
                    .find_map(|prefix| file_name.strip_prefix(prefix.as_str()))?;
                rest.split('-').next()?.parse::<u32>().ok()
            });
            let Some(pid) = owner_pid else {
                continue;
            };
            if !is_abandoned_pid(pid) {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let removed = if kind.is_dir() {
                fs::remove_dir_all(entry.path())
            } else {
                fs::remove_file(entry.path())
            };
            match removed {
                Ok(()) => {}
                #[cfg(windows)]
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {}
                Err(err) => {
                    return Err(err)
                        .while_doing("could not delete files left by an earlier update");
                }
            }
        }
        Ok(())
    }
}

fn folder_is_writable(folder: &Path) -> bool {
    #[cfg(unix)]
    {
        access(folder, Access::WRITE_OK | Access::EXEC_OK).is_ok()
    }
    #[cfg(windows)]
    {
        tempfile::Builder::new()
            .prefix(".pigeon-write-check-")
            .tempfile_in(folder)
            .is_ok()
    }
}

fn is_abandoned_pid(raw_pid: u32) -> bool {
    #[cfg(unix)]
    {
        i32::try_from(raw_pid)
            .ok()
            .and_then(Pid::from_raw)
            .is_some_and(|pid| test_kill_process(pid) == Err(Errno::SRCH))
    }
    #[cfg(windows)]
    {
        raw_pid != std::process::id()
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug, Deserialize)]
pub(crate) struct BundleRelease {
    #[serde(rename = "CFBundleShortVersionString")]
    pub version: String,
    #[serde(
        rename = "PigeonMaxSchemaVersion",
        default = "unmarked_max_schema_version"
    )]
    pub max_schema_version: i32,
}

/// What `codesign -dv` reports. The default describes an unsigned bundle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) struct CodeIdentity {
    pub identifier: Option<String>,
    pub team_id: Option<String>,
    /// Neither unsigned nor signed ad-hoc.
    pub has_certificate: bool,
}

#[cfg(target_os = "macos")]
impl CodeIdentity {
    fn parse(details: &str) -> Self {
        let field = |name: &str| {
            details
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
                .map(str::to_string)
        };
        Self {
            identifier: field("Identifier"),
            team_id: field("TeamIdentifier").filter(|team_id| team_id != "not set"),
            has_certificate: field("Signature").as_deref() != Some("adhoc"),
        }
    }
}

/// Which code identities may replace the running app. The Ed25519 key authorizes a release, so the
/// Apple team may change from one version to the next.
#[derive(Debug, Clone)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) struct TrustPolicy {
    pub codesign: PathBuf,
    pub bundle_ids: Vec<String>,
    /// When not empty, only these Apple teams may sign an update.
    pub pinned_team_ids: Vec<String>,
    pub running: CodeIdentity,
}

impl TrustPolicy {
    pub fn verify(&self, candidate: &AppBundle) -> Result<(), UpdateError> {
        #[cfg(target_os = "macos")]
        {
            candidate.verify_code_signature(&self.codesign)?;
            let identity = candidate.code_identity(&self.codesign)?;

            let identifier = identity.identifier.as_deref().unwrap_or_default();
            if !self.bundle_ids.iter().any(|trusted| trusted == identifier) {
                return Err(UpdateError::UntrustedIdentity(format!(
                    "bundle identifier {identifier:?}"
                )));
            }

            if !self.pinned_team_ids.is_empty() {
                let team_id = identity
                    .team_id
                    .as_ref()
                    .filter(|team_id| self.pinned_team_ids.contains(team_id))
                    .ok_or_else(|| {
                        UpdateError::UntrustedIdentity(format!("team {:?}", identity.team_id))
                    })?;
                return candidate.verify_signed_by_team(&self.codesign, team_id);
            }
            if self.running.has_certificate {
                return candidate.verify_signed_by_apple_developer(&self.codesign);
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = candidate;
            Ok(())
        }
    }
}

pub(crate) fn failure_text(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    match stderr.trim() {
        "" => output.status.to_string(),
        text => text.to_string(),
    }
}

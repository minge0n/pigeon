use std::fs;
#[cfg(not(target_os = "macos"))]
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
#[cfg(not(target_os = "macos"))]
use std::path::PathBuf;
use std::process::Command;

use semver::Version;
use tempfile::TempDir;

#[cfg(target_os = "macos")]
use crate::bundle::BundleRelease;
use crate::bundle::{AppBundle, TrustPolicy, failure_text};
#[cfg(target_os = "macos")]
use crate::error::IncompatibleMailbox;
use crate::error::{IoContext, UpdateError};

#[cfg(target_os = "macos")]
const DITTO: &str = "/usr/bin/ditto";
#[cfg(target_os = "macos")]
const BUNDLE_NAME: &str = "Pigeon.app";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) enum ArchiveKind {
    Zip,
    GzipTar,
    PeExecutable,
    ElfBinary,
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn detect_archive_kind(header: &[u8]) -> Option<ArchiveKind> {
    if header.starts_with(b"PK\x03\x04") {
        Some(ArchiveKind::Zip)
    } else if header.starts_with(&[0x1f, 0x8b]) {
        Some(ArchiveKind::GzipTar)
    } else if header.starts_with(b"MZ") {
        Some(ArchiveKind::PeExecutable)
    } else if header.starts_with(b"\x7fELF") {
        Some(ArchiveKind::ElfBinary)
    } else {
        None
    }
}

/// Creates a private folder next to the app, so the final rename never crosses a volume.
pub(crate) fn create_staging_dir(installed: &AppBundle) -> Result<TempDir, UpdateError> {
    let (folder, _) = installed.location()?;
    let prefix = installed.staging_prefix()?;
    let mut builder = tempfile::Builder::new();
    builder.prefix(&prefix);
    #[cfg(unix)]
    builder.permissions(fs::Permissions::from_mode(0o700));
    builder
        .tempdir_in(folder)
        .while_doing("could not create a folder for the update")
}

/// A new app that passed every check and waits next to the installed one. Dropping it deletes it.
#[derive(Debug)]
pub struct StagedUpdate {
    staged: AppBundle,
    installed: AppBundle,
    trust: TrustPolicy,
    _staging_dir: TempDir,
}

impl StagedUpdate {
    pub(crate) fn unpack(
        archive: &Path,
        staging_dir: TempDir,
        version: &Version,
        mailbox_schema_version: i32,
        installed: AppBundle,
        trust: TrustPolicy,
    ) -> Result<Self, UpdateError> {
        #[cfg(target_os = "macos")]
        {
            let unpacked = staging_dir.path().join("unpacked");
            let output = Command::new(DITTO)
                .args(["-x", "-k"])
                .args([archive, &unpacked])
                .output()
                .while_doing("could not run ditto")?;
            if !output.status.success() {
                return Err(UpdateError::InvalidBundle(format!(
                    "could not unpack the archive: {}",
                    failure_text(&output)
                )));
            }
            fs::remove_file(archive).while_doing("could not delete the unpacked archive")?;

            let staged = AppBundle::at(unpacked.join(BUNDLE_NAME));
            verify_layout(&staged)?;
            staged.clear_quarantine()?;
            trust.verify(&staged)?;
            verify_release(&staged, version, mailbox_schema_version)?;
            Ok(Self {
                staged,
                installed,
                trust,
                _staging_dir: staging_dir,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (version, mailbox_schema_version);
            let unpacked = staging_dir.path().join("unpacked");
            fs::create_dir_all(&unpacked)
                .while_doing("could not create the unpacked update directory")?;
            let (_, installed_name) = installed.location()?;
            let staged_path = unpack_portable_binary(archive, &unpacked, installed_name)?;
            fs::remove_file(archive).while_doing("could not delete the unpacked archive")?;

            let staged = AppBundle::at(staged_path);
            trust.verify(&staged)?;
            Ok(Self {
                staged,
                installed,
                trust,
                _staging_dir: staging_dir,
            })
        }
    }

    /// Checks the staged app again, because it may have waited for days, then puts it in place of
    /// the installed one. Returns the installed app.
    pub fn install(self) -> Result<AppBundle, UpdateError> {
        self.trust.verify(&self.staged)?;
        replace_bundle(&self.installed, &self.staged)?;
        Ok(self.installed.clone())
    }
}

#[cfg(not(target_os = "macos"))]
fn read_archive_kind(archive: &Path) -> Result<Option<ArchiveKind>, UpdateError> {
    let mut file = fs::File::open(archive).while_doing("could not read the downloaded archive")?;
    let mut header = [0u8; 4];
    let read = file
        .read(&mut header)
        .while_doing("could not read the downloaded archive")?;
    Ok(detect_archive_kind(&header[..read]))
}

#[cfg(not(target_os = "macos"))]
fn unpack_portable_binary(
    archive: &Path,
    unpacked: &Path,
    installed_name: &str,
) -> Result<PathBuf, UpdateError> {
    let kind = read_archive_kind(archive)?;
    let staged_binary = match kind {
        #[cfg(target_os = "windows")]
        Some(ArchiveKind::PeExecutable) => {
            let target = unpacked.join(installed_name);
            fs::copy(archive, &target).while_doing("could not stage the update binary")?;
            target
        }
        #[cfg(target_os = "windows")]
        Some(ArchiveKind::Zip) => {
            let output = Command::new("tar")
                .args(["-xf"])
                .arg(archive)
                .arg("-C")
                .arg(unpacked)
                .output()
                .while_doing("could not run tar to unpack the update")?;
            if !output.status.success() {
                return Err(UpdateError::InvalidBundle(format!(
                    "could not unpack the archive: {}",
                    failure_text(&output)
                )));
            }
            let root = fs::canonicalize(unpacked).while_doing("could not read the new app")?;
            reject_escaping_symlinks(&root, &root)?;
            find_staged_binary(&root, installed_name)?
        }
        #[cfg(not(target_os = "windows"))]
        Some(ArchiveKind::ElfBinary) => {
            let target = unpacked.join(installed_name);
            fs::copy(archive, &target).while_doing("could not stage the update binary")?;
            target
        }
        #[cfg(not(target_os = "windows"))]
        Some(ArchiveKind::GzipTar) => {
            let output = Command::new("tar")
                .args(["-xzf"])
                .arg(archive)
                .arg("-C")
                .arg(unpacked)
                .output()
                .while_doing("could not run tar to unpack the update")?;
            if !output.status.success() {
                return Err(UpdateError::InvalidBundle(format!(
                    "could not unpack the archive: {}",
                    failure_text(&output)
                )));
            }
            let root = fs::canonicalize(unpacked).while_doing("could not read the new app")?;
            reject_escaping_symlinks(&root, &root)?;
            find_staged_binary(&root, installed_name)?
        }
        #[cfg(not(target_os = "windows"))]
        Some(ArchiveKind::Zip) => {
            let output = Command::new("unzip")
                .args(["-q"])
                .arg(archive)
                .arg("-d")
                .arg(unpacked)
                .output()
                .while_doing("could not run unzip to unpack the update")?;
            if !output.status.success() {
                return Err(UpdateError::InvalidBundle(format!(
                    "could not unpack the archive: {}",
                    failure_text(&output)
                )));
            }
            let root = fs::canonicalize(unpacked).while_doing("could not read the new app")?;
            reject_escaping_symlinks(&root, &root)?;
            find_staged_binary(&root, installed_name)?
        }
        _ => {
            return Err(UpdateError::InvalidBundle(
                "unsupported update archive format for this platform".to_string(),
            ));
        }
    };

    #[cfg(unix)]
    fs::set_permissions(&staged_binary, fs::Permissions::from_mode(0o755))
        .while_doing("could not mark the updated binary executable")?;

    Ok(staged_binary)
}

#[cfg(not(target_os = "macos"))]
fn find_staged_binary(root: &Path, installed_name: &str) -> Result<PathBuf, UpdateError> {
    let direct = root.join(installed_name);
    if direct.is_file() {
        return Ok(direct);
    }
    let fallback_name = if cfg!(windows) {
        "pigeon.exe"
    } else {
        AppBundle::EXECUTABLE_NAME
    };
    let fallback = root.join(fallback_name);
    if fallback.is_file() {
        return Ok(fallback);
    }
    for entry in fs::read_dir(root).while_doing("could not inspect unpacked update")? {
        let entry = entry.while_doing("could not inspect unpacked update")?;
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let nested = entry.path().join(installed_name);
            if nested.is_file() {
                return Ok(nested);
            }
            let nested_fallback = entry.path().join(fallback_name);
            if nested_fallback.is_file() {
                return Ok(nested_fallback);
            }
        }
    }
    Err(UpdateError::InvalidBundle(format!(
        "the archive has no {installed_name} binary"
    )))
}

#[cfg(target_os = "macos")]
fn verify_layout(bundle: &AppBundle) -> Result<(), UpdateError> {
    let missing = |what: &str| UpdateError::InvalidBundle(format!("the archive has no {what}"));
    let is_dir = fs::symlink_metadata(bundle.path()).is_ok_and(|meta| meta.is_dir());
    if !is_dir {
        return Err(missing(BUNDLE_NAME));
    }
    let is_executable = fs::symlink_metadata(bundle.executable())
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o100 != 0);
    if !is_executable {
        return Err(missing("Contents/MacOS/pigeon program"));
    }
    let root = fs::canonicalize(bundle.path()).while_doing("could not read the new app")?;
    reject_escaping_symlinks(&root, &root)
}

fn reject_escaping_symlinks(folder: &Path, root: &Path) -> Result<(), UpdateError> {
    for entry in fs::read_dir(folder).while_doing("could not read the new app")? {
        let entry = entry.while_doing("could not read the new app")?;
        let kind = entry
            .file_type()
            .while_doing("could not read the new app")?;
        if kind.is_dir() {
            reject_escaping_symlinks(&entry.path(), root)?;
        } else if kind.is_symlink() {
            let stays_inside =
                fs::canonicalize(entry.path()).is_ok_and(|target| target.starts_with(root));
            if !stays_inside {
                return Err(UpdateError::InvalidBundle(format!(
                    "link {} points outside the app",
                    entry.path().display()
                )));
            }
        }
    }
    Ok(())
}

/// Without this check, a release whose bundle still carries an old version would be offered again
/// after every restart. An app that cannot open the mailbox would not start at all.
#[cfg(target_os = "macos")]
fn verify_release(
    bundle: &AppBundle,
    expected: &Version,
    mailbox_schema_version: i32,
) -> Result<(), UpdateError> {
    let BundleRelease {
        version,
        max_schema_version,
    } = bundle.info_plist()?;
    if version != expected.to_string() {
        return Err(UpdateError::InvalidBundle(format!(
            "the release is {expected}, but the app inside is {version}"
        )));
    }
    if max_schema_version < mailbox_schema_version {
        return Err(IncompatibleMailbox {
            version: expected.clone(),
            supported: max_schema_version,
            found: mailbox_schema_version,
        }
        .into());
    }
    Ok(())
}

fn replace_bundle(installed: &AppBundle, replacement: &AppBundle) -> Result<(), UpdateError> {
    let backup = installed.backup_path()?;
    fs::rename(installed.path(), &backup).while_doing("could not move the installed app aside")?;
    if let Err(source) = fs::rename(replacement.path(), installed.path()) {
        return Err(match fs::rename(&backup, installed.path()) {
            Ok(()) => UpdateError::Io {
                action: "could not put the new app in place",
                source,
            },
            Err(source) => UpdateError::RollbackFailed { backup, source },
        });
    }
    let cleanup = if backup.is_dir() {
        fs::remove_dir_all(&backup)
    } else {
        fs::remove_file(&backup)
    };
    if let Err(err) = cleanup {
        tracing::warn!(error = %err, backup = %backup.display(), "could not delete the old app");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_swap_puts_the_installed_app_back() {
        let folder = TempDir::new().expect("folder");
        let installed = AppBundle::at(folder.path().join("Pigeon.app"));
        fs::create_dir_all(installed.path().join("Contents")).expect("installed app");
        let vanished = AppBundle::at(folder.path().join("staged/Pigeon.app"));

        let error = replace_bundle(&installed, &vanished).expect_err("nothing to install");
        assert!(matches!(error, UpdateError::Io { .. }), "{error}");
        assert!(installed.path().join("Contents").is_dir());
        assert_eq!(fs::read_dir(folder.path()).expect("list").count(), 1);
    }

    #[test]
    fn archive_kind_sniffs_zip_gzip_pe_and_elf_headers() {
        assert_eq!(
            detect_archive_kind(b"PK\x03\x04rest"),
            Some(ArchiveKind::Zip)
        );
        assert_eq!(
            detect_archive_kind(b"\x1f\x8b\x08\x00"),
            Some(ArchiveKind::GzipTar)
        );
        assert_eq!(
            detect_archive_kind(b"MZ\x90\x00"),
            Some(ArchiveKind::PeExecutable)
        );
        assert_eq!(
            detect_archive_kind(b"\x7fELF\x02\x01"),
            Some(ArchiveKind::ElfBinary)
        );
        assert_eq!(detect_archive_kind(b"plain text"), None);
    }

    #[test]
    fn replace_bundle_swaps_single_file_binaries_and_removes_backup() {
        let folder = TempDir::new().expect("folder");
        let installed = AppBundle::at(folder.path().join("pigeon.exe"));
        let staged_dir = folder.path().join("staged");
        fs::create_dir_all(&staged_dir).expect("staged dir");
        let replacement = AppBundle::at(staged_dir.join("pigeon.exe"));
        fs::write(installed.path(), b"old-binary").expect("old");
        fs::write(replacement.path(), b"new-binary").expect("new");

        replace_bundle(&installed, &replacement).expect("swap");
        assert_eq!(fs::read(installed.path()).expect("read new"), b"new-binary");
        assert_eq!(
            fs::read_dir(folder.path())
                .expect("list")
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().contains(".backup-"))
                .count(),
            0
        );
    }
}

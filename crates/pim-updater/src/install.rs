use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use semver::Version;
use tempfile::TempDir;

use crate::bundle::{AppBundle, BundleRelease, TrustPolicy, failure_text};
use crate::error::{IncompatibleMailbox, IoContext, UpdateError};

const DITTO: &str = "/usr/bin/ditto";
const BUNDLE_NAME: &str = "Pigeon.app";

/// Creates a private folder next to the app, so the final rename never crosses a volume.
pub(crate) fn create_staging_dir(installed: &AppBundle) -> Result<TempDir, UpdateError> {
    let (folder, _) = installed.location()?;
    tempfile::Builder::new()
        .prefix(&installed.staging_prefix()?)
        .permissions(fs::Permissions::from_mode(0o700))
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

    /// Checks the staged app again, because it may have waited for days, then puts it in place of
    /// the installed one. Returns the installed app.
    pub fn install(self) -> Result<AppBundle, UpdateError> {
        self.trust.verify(&self.staged)?;
        replace_bundle(&self.installed, &self.staged)?;
        Ok(self.installed.clone())
    }
}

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
    if let Err(err) = fs::remove_dir_all(&backup) {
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
}

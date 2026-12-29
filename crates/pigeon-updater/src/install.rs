use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use semver::Version;
use tempfile::TempDir;

#[cfg(target_os = "macos")]
use crate::bundle::BundleRelease;
use crate::bundle::{AppBundle, TrustPolicy, failure_text};
#[cfg(not(target_os = "macos"))]
use crate::bundle::{hash_regular_file, verify_regular_file_sha256};
use crate::error::{IncompatibleMailbox, IoContext, UpdateError};
use crate::manifest::{Sha256Digest, UNMARKED_MAX_SCHEMA_VERSION};
#[cfg(target_os = "windows")]
use crate::relaunch::strip_windows_verbatim_prefix;

pub const EMBEDDED_RELEASE_META_PREFIX: &[u8] = b"PIGEON_RELEASE_META_V1\0";
const MAX_EMBEDDED_META_BYTES: usize = 256;
const EMBEDDED_META_OVERLAP: usize = EMBEDDED_RELEASE_META_PREFIX.len() + MAX_EMBEDDED_META_BYTES;
const READ_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedReleaseMetadata {
    pub version: Version,
    pub max_schema_version: i32,
}

pub fn format_embedded_release_metadata(version: &Version, max_schema_version: i32) -> Vec<u8> {
    format!("PIGEON_RELEASE_META_V1\0version={version}\0max_schema_version={max_schema_version}\0")
        .into_bytes()
}

pub fn read_embedded_release_metadata(
    binary: &Path,
) -> Result<Option<EmbeddedReleaseMetadata>, UpdateError> {
    let mut file = fs::File::open(binary).while_doing("could not inspect the staged binary")?;
    let mut buffer = vec![0u8; READ_CHUNK_BYTES + EMBEDDED_META_OVERLAP];
    let mut carry = 0usize;
    loop {
        let read = file
            .read(&mut buffer[carry..])
            .while_doing("could not inspect the staged binary")?;
        if read == 0 {
            return Ok(None);
        }
        let valid_len = carry + read;
        if let Some(meta) = find_embedded_release_metadata(&buffer[..valid_len]) {
            return Ok(Some(meta));
        }
        let keep = valid_len.min(EMBEDDED_META_OVERLAP);
        buffer.copy_within(valid_len - keep..valid_len, 0);
        carry = keep;
    }
}

fn find_embedded_release_metadata(bytes: &[u8]) -> Option<EmbeddedReleaseMetadata> {
    let prefix = EMBEDDED_RELEASE_META_PREFIX;
    let mut offset = 0usize;
    while offset + prefix.len() <= bytes.len() {
        let pos = bytes[offset..]
            .windows(prefix.len())
            .position(|window| window == prefix)?;
        let body_start = offset + pos + prefix.len();
        let body_end = (body_start + MAX_EMBEDDED_META_BYTES).min(bytes.len());
        let body = &bytes[body_start..body_end];
        let Some(first_nul) = body.iter().position(|&b| b == 0) else {
            offset = body_start;
            continue;
        };
        let after_version = &body[first_nul + 1..];
        let Some(second_nul) = after_version.iter().position(|&b| b == 0) else {
            offset = body_start;
            continue;
        };
        if let (Ok(ver_raw), Ok(schema_raw)) = (
            std::str::from_utf8(&body[..first_nul]),
            std::str::from_utf8(&after_version[..second_nul]),
        ) && let (Some(ver_str), Some(schema_str)) = (
            ver_raw.strip_prefix("version="),
            schema_raw.strip_prefix("max_schema_version="),
        ) && let (Ok(version), Ok(max_schema_version)) =
            (Version::parse(ver_str), schema_str.parse::<i32>())
        {
            return Some(EmbeddedReleaseMetadata {
                version,
                max_schema_version,
            });
        }
        offset = body_start;
    }
    None
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn is_appimage_header(header: &[u8]) -> bool {
    header.len() >= 11
        && &header[0..4] == b"\x7fELF"
        && (&header[8..11] == b"AI\x02" || &header[8..11] == b"AI\x01")
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn is_appimage_binary(path: &Path) -> Result<bool, UpdateError> {
    let mut file = fs::File::open(path).while_doing("could not inspect the staged binary")?;
    let mut header = [0u8; 16];
    let read = file
        .read(&mut header)
        .while_doing("could not inspect the staged binary")?;
    Ok(is_appimage_header(&header[..read]))
}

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
    trust: Box<TrustPolicy>,
    _staging_dir: TempDir,
}

impl StagedUpdate {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn unpack(
        archive: &Path,
        expected_archive_sha256: Sha256Digest,
        signed_max_schema_version: Option<i32>,
        staging_dir: TempDir,
        version: &Version,
        current_version: &Version,
        is_channel_switch: bool,
        mailbox_schema_version: i32,
        installed: AppBundle,
        trust: TrustPolicy,
    ) -> Result<Self, UpdateError> {
        #[cfg(target_os = "macos")]
        {
            let _ = (
                expected_archive_sha256,
                signed_max_schema_version,
                current_version,
                is_channel_switch,
            );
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
                trust: Box::new(trust),
                _staging_dir: staging_dir,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut trust = trust;
            verify_regular_file_sha256(archive, expected_archive_sha256)?;
            let unpacked = staging_dir.path().join("unpacked");
            fs::create_dir_all(&unpacked)
                .while_doing("could not create the unpacked update directory")?;
            let (_, installed_name) = installed.location()?;
            let staged_path = unpack_portable_binary(archive, &unpacked, installed_name)?;
            fs::remove_file(archive).while_doing("could not delete the unpacked archive")?;

            let staged_sha256 = hash_regular_file(&staged_path)?;
            trust.expected_staged_sha256 = Some(staged_sha256);

            let staged = AppBundle::at(staged_path);
            verify_portable_release(
                staged.path(),
                version,
                current_version,
                is_channel_switch,
                mailbox_schema_version,
                signed_max_schema_version,
            )?;
            trust.verify(&staged)?;
            Ok(Self {
                staged,
                installed,
                trust: Box::new(trust),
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

#[cfg(target_os = "windows")]
fn windows_bsdtar() -> PathBuf {
    if let Some(root) = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("SYSTEMROOT")) {
        let candidate = PathBuf::from(root).join("System32").join("tar.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("tar")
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
            let clean_archive = strip_windows_verbatim_prefix(archive);
            let clean_unpacked = strip_windows_verbatim_prefix(unpacked);
            let output = Command::new(windows_bsdtar())
                .args(["-xf"])
                .arg(&clean_archive)
                .arg("-C")
                .arg(&clean_unpacked)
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

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn is_regular_non_symlink_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn find_staged_binary(root: &Path, installed_name: &str) -> Result<PathBuf, UpdateError> {
    let direct = root.join(installed_name);
    if is_regular_non_symlink_file(&direct) {
        return Ok(direct);
    }
    let fallback_name = if cfg!(windows) {
        "pigeon.exe"
    } else {
        AppBundle::EXECUTABLE_NAME
    };
    let fallback = root.join(fallback_name);
    if is_regular_non_symlink_file(&fallback) {
        return Ok(fallback);
    }
    for entry in fs::read_dir(root).while_doing("could not inspect unpacked update")? {
        let entry = entry.while_doing("could not inspect unpacked update")?;
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let nested = entry.path().join(installed_name);
            if is_regular_non_symlink_file(&nested) {
                return Ok(nested);
            }
            let nested_fallback = entry.path().join(fallback_name);
            if is_regular_non_symlink_file(&nested_fallback) {
                return Ok(nested_fallback);
            }
        }
    }
    Err(UpdateError::InvalidBundle(format!(
        "the archive has no {installed_name} binary"
    )))
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn verify_portable_release(
    staged_binary: &Path,
    expected: &Version,
    current: &Version,
    is_channel_switch: bool,
    mailbox_schema_version: i32,
    signed_max_schema_version: Option<i32>,
) -> Result<(), UpdateError> {
    if !is_channel_switch && !expected.cmp_precedence(current).is_gt() {
        return Err(UpdateError::InvalidBundle(format!(
            "refusing non-monotonic update from {current} to {expected}"
        )));
    }
    let max_schema_version = match read_embedded_release_metadata(staged_binary)? {
        Some(meta) => {
            if meta.version != *expected {
                return Err(UpdateError::InvalidBundle(format!(
                    "the release is {expected}, but the app inside is {}",
                    meta.version
                )));
            }
            match signed_max_schema_version {
                Some(signed) => meta.max_schema_version.min(signed),
                None => meta.max_schema_version,
            }
        }
        None => match (
            is_appimage_binary(staged_binary)?,
            signed_max_schema_version,
        ) {
            (true, Some(signed)) => signed,
            _ => UNMARKED_MAX_SCHEMA_VERSION,
        },
    };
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

    #[cfg(unix)]
    #[test]
    fn find_staged_binary_rejects_symlinks() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().expect("root");
        let real_target = root.path().join("other.bin");
        fs::write(&real_target, b"\x7fELF").expect("real target");
        symlink(&real_target, root.path().join("pigeon")).expect("symlink");

        let err = find_staged_binary(root.path(), "pigeon").expect_err("symlink must be rejected");
        assert!(matches!(err, UpdateError::InvalidBundle(_)), "{err}");

        let nested = root.path().join("pkg");
        fs::create_dir_all(&nested).expect("nested");
        symlink(&real_target, nested.join("pigeon")).expect("nested symlink");
        let err =
            find_staged_binary(root.path(), "pigeon").expect_err("nested symlink must be rejected");
        assert!(matches!(err, UpdateError::InvalidBundle(_)), "{err}");
    }

    #[test]
    fn verify_portable_release_enforces_monotonicity_version_and_schema() {
        let folder = TempDir::new().expect("folder");
        let v1_0 = Version::parse("1.0.0").expect("v1.0");
        let v1_1 = Version::parse("1.1.0").expect("v1.1");
        let v1_1_alpha = Version::parse("1.1.0-alpha.1").expect("alpha");

        let marked = folder.path().join("pigeon-marked");
        let mut payload = vec![0x7f, b'E', b'L', b'F'];
        payload.extend_from_slice(&vec![0u8; 70_000]);
        payload.extend_from_slice(&format_embedded_release_metadata(&v1_1, 5));
        payload.extend_from_slice(b"trailing");
        fs::write(&marked, &payload).expect("write marked");

        verify_portable_release(&marked, &v1_1, &v1_0, false, 5, None).expect("valid upgrade");

        let non_monotonic = verify_portable_release(&marked, &v1_0, &v1_1, false, 5, None)
            .expect_err("downgrade without channel switch must fail");
        assert!(
            matches!(non_monotonic, UpdateError::InvalidBundle(_)),
            "{non_monotonic}"
        );

        let wrong_version = verify_portable_release(&marked, &v1_1_alpha, &v1_0, false, 5, None)
            .expect_err("embedded version mismatch must fail");
        assert!(
            matches!(wrong_version, UpdateError::InvalidBundle(_)),
            "{wrong_version}"
        );

        let incompatible = verify_portable_release(&marked, &v1_1, &v1_0, false, 6, None)
            .expect_err("schema 5 binary cannot open schema 6 mailbox");
        assert!(
            matches!(incompatible, UpdateError::IncompatibleMailbox(_)),
            "{incompatible}"
        );

        let unmarked = folder.path().join("pigeon-unmarked");
        fs::write(&unmarked, b"\x7fELFplain-old-binary").expect("write unmarked");
        verify_portable_release(
            &unmarked,
            &v1_1,
            &v1_0,
            false,
            UNMARKED_MAX_SCHEMA_VERSION,
            None,
        )
        .expect("unmarked binary opens schema 3");
        let unmarked_err = verify_portable_release(
            &unmarked,
            &v1_1,
            &v1_0,
            false,
            UNMARKED_MAX_SCHEMA_VERSION + 1,
            Some(5),
        )
        .expect_err("unmarked non-AppImage binary must not bypass embedded metadata check");
        assert!(
            matches!(unmarked_err, UpdateError::IncompatibleMailbox(_)),
            "{unmarked_err}"
        );
    }

    #[test]
    fn embedded_release_metadata_waits_for_closing_nul_across_chunk_boundary() {
        let folder = TempDir::new().expect("folder");
        let bin = folder.path().join("pigeon-split-digits");
        let version = Version::parse("1.2.0").expect("v1.2.0");
        let record = format_embedded_release_metadata(&version, 12);
        let first_read_len = READ_CHUNK_BYTES + EMBEDDED_META_OVERLAP;
        // Position the record so the first read stops right after "...max_schema_version=1"
        // and before "2\0".
        let prefix_len = record.len() - 2;
        let pad_len = first_read_len - prefix_len;

        let mut payload = vec![0x90u8; pad_len];
        payload.extend_from_slice(&record);
        payload.extend_from_slice(b"trailing");
        fs::write(&bin, &payload).expect("write split-digit binary");

        assert_eq!(
            read_embedded_release_metadata(&bin).expect("read metadata"),
            Some(EmbeddedReleaseMetadata {
                version,
                max_schema_version: 12,
            })
        );
    }

    #[test]
    fn verify_portable_release_accepts_signed_schema_for_compressed_appimage_and_rejects_downgrades()
     {
        let folder = TempDir::new().expect("folder");
        let v1_0 = Version::parse("1.0.0").expect("v1.0");
        let v1_1 = Version::parse("1.1.0").expect("v1.1");

        // Mock AppImage Type 2 ELF header (AI\x02 at offset 8) followed by a SquashFS magic header
        // (`hsqs`) whose compressed payload hides PIGEON_RELEASE_META_V1 from raw byte scans.
        let appimage = folder.path().join("Pigeon-1.1.0-x86_64.AppImage");
        let mut payload = vec![0u8; 64];
        payload[0..4].copy_from_slice(b"\x7fELF");
        payload[4..8].copy_from_slice(&[2, 1, 1, 0]);
        payload[8..11].copy_from_slice(b"AI\x02");
        payload.extend_from_slice(b"hsqscompressed-squashfs-image-bytes");
        fs::write(&appimage, &payload).expect("write mock appimage");

        assert!(is_appimage_binary(&appimage).expect("detect appimage"));
        assert_eq!(
            read_embedded_release_metadata(&appimage).expect("scan appimage"),
            None
        );

        verify_portable_release(&appimage, &v1_1, &v1_0, false, 5, Some(5))
            .expect("AppImage with Ed25519-signed max_schema_version=5 must pass");

        let downgrade = verify_portable_release(&appimage, &v1_1, &v1_0, false, 5, Some(3))
            .expect_err("AppImage with signed max_schema_version=3 must reject schema 5 mailbox");
        assert!(
            matches!(
                downgrade,
                UpdateError::IncompatibleMailbox(IncompatibleMailbox {
                    supported: 3,
                    found: 5,
                    ..
                })
            ),
            "{downgrade}"
        );

        let unsigned = verify_portable_release(&appimage, &v1_1, &v1_0, false, 5, None)
            .expect_err("AppImage without signed max_schema_version must fall back to schema 3");
        assert!(
            matches!(
                unsigned,
                UpdateError::IncompatibleMailbox(IncompatibleMailbox {
                    supported: UNMARKED_MAX_SCHEMA_VERSION,
                    found: 5,
                    ..
                })
            ),
            "{unsigned}"
        );
    }
}

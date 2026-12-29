use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use pigeon_core::email_ast::EmailAst;
use pigeon_core::model::{AccountId, MessageId, normalize_filename_nfc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{StoreError, StoreResult};

const ZSTD_COMPRESSION_LEVEL: i32 = 3;
pub const EMAIL_AST_CACHE_VERSION: u32 = 2;
const MAX_BLOB_FILENAME_BYTES: usize = 200;
const MAX_BLOB_EXTENSION_BYTES: usize = 48;

#[derive(Serialize)]
struct CachedEmailAstRef<'a> {
    ast_cache_version: u32,
    ast: &'a EmailAst,
}

#[derive(Deserialize)]
struct CachedEmailAst {
    ast_cache_version: u32,
    ast: EmailAst,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredBlob {
    pub relpath: String,
    pub sha256_hex: String,
    pub raw_len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderedHtmlKind {
    Novel,
    Quoted,
}

impl RenderedHtmlKind {
    fn suffix(self) -> &'static str {
        match self {
            Self::Novel => "novel.html",
            Self::Quoted => "quoted.html",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BlobStore {
    root: PathBuf,
}

impl BlobStore {
    pub fn new(root: impl Into<PathBuf>) -> StoreResult<Self> {
        let root = root.into();
        create_private_dir_all(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn resolve_path(&self, relpath: &str) -> StoreResult<PathBuf> {
        if relpath.is_empty() || relpath.contains(['\\', '\0']) {
            return Err(StoreError::InvalidBlobPath(relpath.to_string()));
        }
        let rel = Path::new(relpath);
        if rel.is_absolute() {
            return Err(StoreError::InvalidBlobPath(relpath.to_string()));
        }

        let mut resolved = self.root.clone();
        let mut segment_count = 0usize;
        for component in rel.components() {
            match component {
                Component::Normal(part) => {
                    let Some(segment) = part.to_str() else {
                        return Err(StoreError::InvalidBlobPath(relpath.to_string()));
                    };
                    if !is_safe_path_segment(segment) {
                        return Err(StoreError::InvalidBlobPath(relpath.to_string()));
                    }
                    resolved.push(part);
                    if !resolved.starts_with(&self.root) {
                        return Err(StoreError::InvalidBlobPath(relpath.to_string()));
                    }
                    segment_count += 1;
                }
                _ => return Err(StoreError::InvalidBlobPath(relpath.to_string())),
            }
        }
        if segment_count == 0 || !resolved.starts_with(&self.root) {
            return Err(StoreError::InvalidBlobPath(relpath.to_string()));
        }
        Ok(resolved)
    }

    pub fn write_raw_eml(&self, account_id: AccountId, raw_eml: &[u8]) -> StoreResult<StoredBlob> {
        let hash = sha256_hex(raw_eml);
        let shard = &hash[..2];
        let relpath = format!("{account_id}/eml/{shard}/{hash}.eml.zst");
        let dest = self.resolve_path(&relpath)?;
        let compressed = zstd::encode_all(Cursor::new(raw_eml), ZSTD_COMPRESSION_LEVEL)?;
        atomic_write(&dest, &compressed)?;
        Ok(StoredBlob {
            relpath,
            sha256_hex: hash,
            raw_len: raw_eml.len() as u64,
        })
    }

    pub fn read_raw_eml(
        &self,
        relpath: &str,
        expected_sha256: Option<&str>,
    ) -> StoreResult<Vec<u8>> {
        let path = self.resolve_path(relpath)?;
        let compressed = fs::read(path)?;
        let raw = zstd::decode_all(Cursor::new(compressed))?;
        verify_checksum(&raw, expected_sha256)?;
        Ok(raw)
    }

    pub fn write_email_ast(
        &self,
        account_id: AccountId,
        message_id: MessageId,
        ast: &EmailAst,
    ) -> StoreResult<String> {
        let msg_str = message_id.to_string();
        let shard = &msg_str[..2];
        let relpath = format!("{account_id}/rendered/{shard}/{msg_str}.ast.json");
        let dest = self.resolve_path(&relpath)?;
        let cached = CachedEmailAstRef {
            ast_cache_version: EMAIL_AST_CACHE_VERSION,
            ast,
        };
        let json = serde_json::to_vec(&cached)?;
        atomic_write(&dest, &json)?;
        Ok(relpath)
    }

    pub fn read_email_ast(&self, relpath: &str) -> StoreResult<EmailAst> {
        let path = self.resolve_path(relpath)?;
        let bytes = fs::read(path)?;
        let cached: CachedEmailAst = serde_json::from_slice(&bytes)
            .map_err(|_| StoreError::CorruptData("stale email ast cache format".to_string()))?;
        if cached.ast_cache_version != EMAIL_AST_CACHE_VERSION {
            return Err(StoreError::CorruptData(format!(
                "stale email ast cache version {}",
                cached.ast_cache_version
            )));
        }
        Ok(cached.ast)
    }

    pub fn write_rendered_html(
        &self,
        account_id: AccountId,
        message_id: MessageId,
        kind: RenderedHtmlKind,
        html: &str,
    ) -> StoreResult<String> {
        let msg_str = message_id.to_string();
        let shard = &msg_str[..2];
        let relpath = format!("{account_id}/rendered/{shard}/{msg_str}.{}", kind.suffix());
        let dest = self.resolve_path(&relpath)?;
        atomic_write(&dest, html.as_bytes())?;
        Ok(relpath)
    }

    pub fn read_rendered_html(&self, relpath: &str) -> StoreResult<String> {
        let path = self.resolve_path(relpath)?;
        Ok(fs::read_to_string(path)?)
    }

    pub fn write_ics(&self, account_id: AccountId, raw_ics: &str) -> StoreResult<StoredBlob> {
        let bytes = raw_ics.as_bytes();
        let hash = sha256_hex(bytes);
        let shard = &hash[..2];
        let relpath = format!("{account_id}/ics/{shard}/{hash}.ics");
        let dest = self.resolve_path(&relpath)?;
        atomic_write(&dest, bytes)?;
        Ok(StoredBlob {
            relpath,
            sha256_hex: hash,
            raw_len: bytes.len() as u64,
        })
    }

    pub fn read_ics(&self, relpath: &str, expected_sha256: Option<&str>) -> StoreResult<String> {
        let path = self.resolve_path(relpath)?;
        let bytes = fs::read(path)?;
        verify_checksum(&bytes, expected_sha256)?;
        String::from_utf8(bytes).map_err(|err| StoreError::CorruptData(err.to_string()))
    }

    pub fn write_attachment(
        &self,
        account_id: AccountId,
        filename: &str,
        bytes: &[u8],
    ) -> StoreResult<StoredBlob> {
        let nfc_name = cap_blob_filename(&normalize_filename_nfc(filename));
        if nfc_name.contains(':') || !is_safe_path_segment(&nfc_name) {
            return Err(StoreError::InvalidBlobPath(nfc_name));
        }
        let hash = sha256_hex(bytes);
        let shard = &hash[..2];
        let relpath = format!("{account_id}/attachments/{shard}/{hash}/{nfc_name}");
        let dest = self.resolve_path(&relpath)?;
        atomic_write(&dest, bytes)?;
        mark_downloaded_file_untrusted(&dest);
        Ok(StoredBlob {
            relpath,
            sha256_hex: hash,
            raw_len: bytes.len() as u64,
        })
    }

    pub fn read_attachment(
        &self,
        relpath: &str,
        expected_sha256: Option<&str>,
    ) -> StoreResult<Vec<u8>> {
        let path = self.resolve_path(relpath)?;
        let bytes = fs::read(path)?;
        verify_checksum(&bytes, expected_sha256)?;
        Ok(bytes)
    }

    pub fn delete_blob(&self, relpath: &str) -> StoreResult<()> {
        let path = self.resolve_path(relpath)?;
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(StoreError::Io(err)),
        }
    }

    pub fn delete_account_dir(&self, account_id: AccountId) -> StoreResult<()> {
        let path = self.resolve_path(&account_id.to_string())?;
        match fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(StoreError::Io(err)),
        }
    }

    pub fn delete_account_mail_blobs(&self, account_id: AccountId) -> StoreResult<()> {
        let account_dir = self.resolve_path(&account_id.to_string())?;
        for subdir in ["eml", "rendered", "attachments"] {
            let path = account_dir.join(subdir);
            match fs::remove_dir_all(path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(StoreError::Io(err)),
            }
        }
        match fs::remove_dir(&account_dir) {
            Ok(()) => Ok(()),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                Ok(())
            }
            Err(err) => Err(StoreError::Io(err)),
        }
    }

    pub fn delete_all_blobs(&self) -> StoreResult<()> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                create_private_dir_all(&self.root)?;
                return Ok(());
            }
            Err(err) => return Err(StoreError::Io(err)),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let result = if path.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            match result {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(StoreError::Io(err)),
            }
        }
        create_private_dir_all(&self.root)?;
        Ok(())
    }

    pub fn delete_all_rendered_ast_blobs(&self) -> StoreResult<usize> {
        let mut deleted = 0usize;
        delete_ast_files_recursive(&self.root, &mut deleted)?;
        Ok(deleted)
    }

    pub fn total_bytes(&self) -> u64 {
        dir_size_recursive(&self.root)
    }
}

fn truncate_utf8_trimmed(text: &str, max_bytes: usize) -> &str {
    text[..text.floor_char_boundary(max_bytes)]
        .trim_end_matches(|ch: char| ch == '.' || ch.is_whitespace())
}

fn cap_blob_filename(nfc_name: &str) -> String {
    if nfc_name.len() <= MAX_BLOB_FILENAME_BYTES {
        return nfc_name.to_string();
    }
    cap_blob_filename_to(nfc_name, MAX_BLOB_FILENAME_BYTES)
}

fn cap_blob_filename_to(nfc_name: &str, max_bytes: usize) -> String {
    let candidate = if let Some((stem, ext)) = nfc_name.rsplit_once('.')
        && !ext.is_empty()
        && ext.len() <= MAX_BLOB_EXTENSION_BYTES
        && ext.len() + 1 < max_bytes
    {
        let max_stem_bytes = max_bytes - ext.len() - 1;
        let shortened_stem = truncate_utf8_trimmed(stem, max_stem_bytes);
        if shortened_stem.is_empty() {
            format!("attachment.{ext}")
        } else {
            format!("{shortened_stem}.{ext}")
        }
    } else {
        let cut = truncate_utf8_trimmed(nfc_name, max_bytes);
        match cut.rsplit_once('.') {
            Some((head, tail)) => format!("{head}_{tail}"),
            None => cut.to_string(),
        }
    };
    let normalized = normalize_filename_nfc(&candidate);
    if normalized.len() <= MAX_BLOB_FILENAME_BYTES {
        normalized
    } else {
        cap_blob_filename_to(nfc_name, max_bytes.saturating_sub(1))
    }
}

fn is_safe_path_segment(segment: &str) -> bool {
    if segment.is_empty() || segment.contains(['/', '\\', '\0']) || matches!(segment, "." | "..") {
        return false;
    }
    #[cfg(windows)]
    if segment.contains(':') {
        return false;
    }
    let mut components = Path::new(segment).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn delete_ast_files_recursive(dir: &Path, deleted: &mut usize) -> StoreResult<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(StoreError::Io(err)),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            delete_ast_files_recursive(&path, deleted)?;
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.ends_with(".ast.json"))
        {
            match fs::remove_file(&path) {
                Ok(()) => *deleted += 1,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(StoreError::Io(err)),
            }
        }
    }
    Ok(())
}

fn dir_size_recursive(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_dir() {
                total = total.saturating_add(dir_size_recursive(&path));
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn verify_checksum(bytes: &[u8], expected: Option<&str>) -> StoreResult<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(StoreError::BlobChecksumMismatch {
            expected: expected.to_string(),
            actual,
        });
    }
    Ok(())
}

fn create_private_dir_all(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn atomic_write(dest: &Path, bytes: &[u8]) -> StoreResult<()> {
    let parent = dest
        .parent()
        .ok_or_else(|| StoreError::InvalidBlobPath(dest.display().to_string()))?;
    fs::create_dir_all(parent)?;

    let tmp_name = format!(".tmp-{}", Uuid::now_v7());
    let tmp_path = parent.join(tmp_name);
    let write_res = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(StoreError::Io(err));
    }

    if let Err(err) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(StoreError::Io(err));
    }

    Ok(())
}

/// Marks a downloaded/staged untrusted file with OS quarantine / Mark-of-the-Web metadata
/// (macOS `com.apple.quarantine` extended attribute, Windows `Zone.Identifier` ADS) best-effort.
pub fn mark_downloaded_file_untrusted(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};
        use std::time::{SystemTime, UNIX_EPOCH};

        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let value = format!("0081;{secs:08x};Pigeon;");
        let _ = Command::new("/usr/bin/xattr")
            .args(["-w", "com.apple.quarantine", &value])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    #[cfg(target_os = "windows")]
    {
        let mut ads = path.as_os_str().to_os_string();
        ads.push(":Zone.Identifier");
        let _ = fs::write(ads, b"[ZoneTransfer]\r\nZoneId=3\r\n");
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod quarantine_tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn write_attachment_marks_file_with_os_quarantine_attribute() {
        let dir = TempDir::new().expect("tempdir");
        let blobs = BlobStore::new(dir.path().to_path_buf()).expect("blob store");
        let account_id = AccountId::new_v7();
        let stored = blobs
            .write_attachment(account_id, "invoice.pdf", b"%PDF-1.4\n")
            .expect("write attachment");
        let full_path = blobs.resolve_path(&stored.relpath).expect("resolve");
        assert!(full_path.is_file());

        #[cfg(target_os = "macos")]
        {
            let output = std::process::Command::new("/usr/bin/xattr")
                .args(["-p", "com.apple.quarantine"])
                .arg(&full_path)
                .output()
                .expect("read xattr");
            assert!(
                output.status.success(),
                "expected com.apple.quarantine xattr on staged attachment: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let attr = String::from_utf8_lossy(&output.stdout);
            assert!(
                attr.starts_with("0081;") && attr.contains(";Pigeon;"),
                "{attr}"
            );
        }
    }
}

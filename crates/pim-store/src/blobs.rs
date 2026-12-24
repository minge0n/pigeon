use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::path::{Component, Path, PathBuf};

use pim_core::email_ast::EmailAst;
use pim_core::model::{AccountId, MessageId, normalize_filename_nfc};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{StoreError, StoreResult};

const ZSTD_COMPRESSION_LEVEL: i32 = 3;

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
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn resolve_path(&self, relpath: &str) -> StoreResult<PathBuf> {
        let rel = Path::new(relpath);
        if rel.is_absolute() || relpath.is_empty() {
            return Err(StoreError::InvalidBlobPath(relpath.to_string()));
        }

        let mut normalized = PathBuf::new();
        for component in rel.components() {
            match component {
                Component::Normal(part) => normalized.push(part),
                _ => return Err(StoreError::InvalidBlobPath(relpath.to_string())),
            }
        }
        Ok(self.root.join(normalized))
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
        let json = serde_json::to_vec(ast)?;
        atomic_write(&dest, &json)?;
        Ok(relpath)
    }

    pub fn read_email_ast(&self, relpath: &str) -> StoreResult<EmailAst> {
        let path = self.resolve_path(relpath)?;
        let bytes = fs::read(path)?;
        Ok(serde_json::from_slice(&bytes)?)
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
        let nfc_name = normalize_filename_nfc(filename);
        let hash = sha256_hex(bytes);
        let shard = &hash[..2];
        let relpath = format!("{account_id}/attachments/{shard}/{hash}/{nfc_name}");
        let dest = self.resolve_path(&relpath)?;
        atomic_write(&dest, bytes)?;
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

fn atomic_write(dest: &Path, bytes: &[u8]) -> StoreResult<()> {
    let parent = dest
        .parent()
        .ok_or_else(|| StoreError::InvalidBlobPath(dest.display().to_string()))?;
    fs::create_dir_all(parent)?;

    let tmp_name = format!(".tmp-{}", Uuid::now_v7());
    let tmp_path = parent.join(tmp_name);
    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp_path)?;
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

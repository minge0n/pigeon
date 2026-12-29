use std::io;
use std::path::PathBuf;

use semver::Version;
use thiserror::Error;

use crate::bundle::InstallBlocker;

/// A release that could not open the local mailbox, because a newer build already migrated it.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "Pigeon {version} opens mailbox schema {supported} at most, but the mailbox on this device \
     has schema {found}. This build stays until a release supports it"
)]
pub struct IncompatibleMailbox {
    pub version: Version,
    pub supported: i32,
    pub found: i32,
}

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("updates are not set up in this build: {0}")]
    NotConfigured(String),
    #[error(transparent)]
    Blocked(#[from] InstallBlocker),
    #[error("update URL must use https: {0}")]
    InsecureUrl(String),
    #[error("update redirect blocked: {0}")]
    RedirectBlocked(String),
    #[error("update server returned HTTP {0}")]
    HttpStatus(u16),
    #[error("the archive of this version is no longer on the update server")]
    ArchiveWithdrawn,
    #[error("update server unreachable: {0}")]
    Transport(String),
    #[error("invalid update manifest: {0}")]
    InvalidManifest(String),
    #[error("version {0} has no download for this platform")]
    NoArtifact(Version),
    #[error("invalid signing key: {0}")]
    InvalidKey(String),
    #[error("update signature does not match the trusted key")]
    SignatureMismatch,
    #[error("download is {actual} bytes, but the signed size is {expected} bytes")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("downloaded archive does not match its signed SHA-256")]
    ChecksumMismatch,
    #[error("invalid app bundle: {0}")]
    InvalidBundle(String),
    #[error(transparent)]
    IncompatibleMailbox(#[from] IncompatibleMailbox),
    #[error("code signature rejected: {0}")]
    CodeSignature(String),
    #[error("untrusted code identity: {0}")]
    UntrustedIdentity(String),
    #[error("the new app could not be installed, and the previous one is at {backup}: {source}")]
    RollbackFailed { backup: PathBuf, source: io::Error },
    #[error("{action}: {source}")]
    Io {
        action: &'static str,
        source: io::Error,
    },
}

pub(crate) trait IoContext<T> {
    fn while_doing(self, action: &'static str) -> Result<T, UpdateError>;
}

impl<T> IoContext<T> for io::Result<T> {
    fn while_doing(self, action: &'static str) -> Result<T, UpdateError> {
        self.map_err(|source| UpdateError::Io { action, source })
    }
}

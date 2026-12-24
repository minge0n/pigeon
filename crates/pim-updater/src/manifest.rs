use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::UpdateError;

/// The mailbox schema of the releases that were packaged before releases named theirs.
pub const UNMARKED_MAX_SCHEMA_VERSION: i32 = 3;

pub(crate) fn unmarked_max_schema_version() -> i32 {
    UNMARKED_MAX_SCHEMA_VERSION
}

/// The release feed, `latest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub version: Version,
    pub pub_date: DateTime<Utc>,
    #[serde(default)]
    pub notes: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_macos_version: Option<MacOsVersion>,
    /// The newest mailbox schema this release can open. No signature covers it, so it only saves a
    /// download: the `Info.plist` inside the signed archive decides.
    #[serde(default = "unmarked_max_schema_version")]
    pub max_schema_version: i32,
    /// Keyed by [`UpdateTarget`] name. Names this version does not know are kept, not rejected.
    pub artifacts: BTreeMap<String, UpdateArtifact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateArtifact {
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub ed25519_signature: String,
}

impl UpdateManifest {
    pub fn parse(json: &[u8]) -> Result<Self, UpdateError> {
        serde_json::from_slice(json).map_err(|err| UpdateError::InvalidManifest(err.to_string()))
    }
}

/// The text an artifact signature covers. It binds the archive to one version and one target, so
/// an old signed archive cannot be offered again under a newer version.
pub fn signing_payload(
    version: &Version,
    target: UpdateTarget,
    sha256: Sha256Digest,
    size_bytes: u64,
) -> String {
    format!("pigeon-update-v1\n{version}\n{target}\n{sha256}\n{size_bytes}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateTarget {
    MacosAarch64,
    MacosX8664,
    MacosUniversal,
}

impl UpdateTarget {
    /// The targets this build can install, best first.
    pub fn for_this_build() -> [Self; 2] {
        let native = if cfg!(target_arch = "aarch64") {
            Self::MacosAarch64
        } else {
            Self::MacosX8664
        };
        [native, Self::MacosUniversal]
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::MacosAarch64 => "macos-aarch64",
            Self::MacosX8664 => "macos-x86_64",
            Self::MacosUniversal => "macos-universal",
        }
    }
}

impl fmt::Display for UpdateTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for UpdateTarget {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        [Self::MacosAarch64, Self::MacosX8664, Self::MacosUniversal]
            .into_iter()
            .find(|target| target.name() == name)
            .ok_or_else(|| format!("unknown update target {name:?}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    pub fn finish(hasher: Sha256) -> Self {
        Self(hasher.finalize().into())
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl FromStr for Sha256Digest {
    type Err = UpdateError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut digest = [0; 32];
        hex::decode_to_slice(text, &mut digest)
            .map_err(|err| UpdateError::InvalidManifest(format!("sha256: {err}")))?;
        Ok(Self(digest))
    }
}

/// A macOS version such as `14.0` or `15.2.1`. Missing parts count as zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct MacOsVersion([u32; 3]);

impl FromStr for MacOsVersion {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = || format!("invalid macOS version {text:?}");
        let mut version = [0; 3];
        for (index, part) in text.trim().split('.').enumerate() {
            let slot = version.get_mut(index).ok_or_else(invalid)?;
            *slot = part.parse().map_err(|_| invalid())?;
        }
        Ok(Self(version))
    }
}

impl fmt::Display for MacOsVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.0;
        write!(f, "{major}.{minor}")?;
        if patch > 0 {
            write!(f, ".{patch}")?;
        }
        Ok(())
    }
}

impl TryFrom<String> for MacOsVersion {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<MacOsVersion> for String {
    fn from(version: MacOsVersion) -> Self {
        version.to_string()
    }
}

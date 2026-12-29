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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_schema_version: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_schema_signature: Option<String>,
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

/// Binds an artifact's supported mailbox schema to its version, target, hash, and size so
/// compressed AppImage updates can verify schema compatibility without unsigned trust.
pub fn schema_signing_payload(
    version: &Version,
    target: UpdateTarget,
    sha256: Sha256Digest,
    size_bytes: u64,
    max_schema_version: i32,
) -> String {
    format!(
        "pigeon-update-schema-v1\n{version}\n{target}\n{sha256}\n{size_bytes}\n{max_schema_version}"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateTarget {
    MacosAarch64,
    MacosX8664,
    MacosUniversal,
    WindowsX8664,
    WindowsAarch64,
    LinuxX8664,
    LinuxAarch64,
}

impl UpdateTarget {
    /// The targets this build can install, best first.
    pub fn for_this_build() -> &'static [Self] {
        Self::for_platform(std::env::consts::OS, std::env::consts::ARCH).unwrap_or(&[])
    }

    pub fn for_platform(os: &str, arch: &str) -> Option<&'static [Self]> {
        match (os, arch) {
            ("macos", "aarch64") => Some(&[Self::MacosAarch64, Self::MacosUniversal]),
            ("macos", "x86_64") => Some(&[Self::MacosX8664, Self::MacosUniversal]),
            ("windows", "aarch64") => Some(&[Self::WindowsAarch64]),
            ("windows", "x86_64") => Some(&[Self::WindowsX8664]),
            ("linux", "aarch64") => Some(&[Self::LinuxAarch64]),
            ("linux", "x86_64") => Some(&[Self::LinuxX8664]),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::MacosAarch64 => "macos-aarch64",
            Self::MacosX8664 => "macos-x86_64",
            Self::MacosUniversal => "macos-universal",
            Self::WindowsX8664 => "windows-x86_64",
            Self::WindowsAarch64 => "windows-aarch64",
            Self::LinuxX8664 => "linux-x86_64",
            Self::LinuxAarch64 => "linux-aarch64",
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
        [
            Self::MacosAarch64,
            Self::MacosX8664,
            Self::MacosUniversal,
            Self::WindowsX8664,
            Self::WindowsAarch64,
            Self::LinuxX8664,
            Self::LinuxAarch64,
        ]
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

pub fn parse_linux_os_release(contents: &str) -> Option<String> {
    let mut pretty = None;
    let mut id = None;
    let mut version_id = None;
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"').trim_matches('\'');
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "PRETTY_NAME" => pretty = Some(value.to_string()),
            "ID" => id = Some(value.to_string()),
            "VERSION_ID" => version_id = Some(value.to_string()),
            _ => {}
        }
    }
    pretty.or_else(|| match (id, version_id) {
        (Some(id), Some(version)) => Some(format!("{id} {version}")),
        (Some(id), None) => Some(id),
        _ => None,
    })
}

pub fn parse_windows_ver_output(output: &str) -> Option<String> {
    let start = output.find('[')?;
    let end = output[start + 1..].find(']')?;
    let inside = output[start + 1..start + 1 + end].trim();
    let version = inside
        .split_whitespace()
        .last()
        .filter(|part| part.chars().all(|c| c.is_ascii_digit() || c == '.'))?;
    (!version.is_empty()).then(|| version.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_target_parses_and_selects_macos_windows_and_linux_targets() {
        for (name, expected) in [
            ("macos-aarch64", UpdateTarget::MacosAarch64),
            ("macos-x86_64", UpdateTarget::MacosX8664),
            ("macos-universal", UpdateTarget::MacosUniversal),
            ("windows-x86_64", UpdateTarget::WindowsX8664),
            ("windows-aarch64", UpdateTarget::WindowsAarch64),
            ("linux-x86_64", UpdateTarget::LinuxX8664),
            ("linux-aarch64", UpdateTarget::LinuxAarch64),
        ] {
            assert_eq!(name.parse::<UpdateTarget>().expect(name), expected);
            assert_eq!(expected.name(), name);
        }

        assert_eq!(
            UpdateTarget::for_platform("macos", "aarch64"),
            Some(&[UpdateTarget::MacosAarch64, UpdateTarget::MacosUniversal][..])
        );
        assert_eq!(
            UpdateTarget::for_platform("macos", "x86_64"),
            Some(&[UpdateTarget::MacosX8664, UpdateTarget::MacosUniversal][..])
        );
        assert_eq!(
            UpdateTarget::for_platform("windows", "x86_64"),
            Some(&[UpdateTarget::WindowsX8664][..])
        );
        assert_eq!(
            UpdateTarget::for_platform("windows", "aarch64"),
            Some(&[UpdateTarget::WindowsAarch64][..])
        );
        assert_eq!(
            UpdateTarget::for_platform("linux", "x86_64"),
            Some(&[UpdateTarget::LinuxX8664][..])
        );
        assert_eq!(
            UpdateTarget::for_platform("linux", "aarch64"),
            Some(&[UpdateTarget::LinuxAarch64][..])
        );
        assert_eq!(UpdateTarget::for_platform("linux", "riscv64"), None);
        assert_eq!(UpdateTarget::for_platform("windows", "i686"), None);
        assert_eq!(UpdateTarget::for_platform("freebsd", "x86_64"), None);
    }

    #[test]
    fn parses_linux_os_release_and_windows_ver_output() {
        let ubuntu = "NAME=\"Ubuntu\"\nID=ubuntu\nVERSION_ID=\"24.04\"\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\n";
        assert_eq!(
            parse_linux_os_release(ubuntu).as_deref(),
            Some("Ubuntu 24.04.1 LTS")
        );

        let minimal = "ID=arch\nVERSION_ID=rolling\n";
        assert_eq!(
            parse_linux_os_release(minimal).as_deref(),
            Some("arch rolling")
        );

        let win11 = "\r\nMicrosoft Windows [Version 10.0.22631.4602]\r\n";
        assert_eq!(
            parse_windows_ver_output(win11).as_deref(),
            Some("10.0.22631.4602")
        );
    }
}

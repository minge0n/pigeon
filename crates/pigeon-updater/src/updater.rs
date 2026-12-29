use std::path::PathBuf;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::process::Command;
use std::time::Duration;

use reqwest::Client;
use reqwest::header::{CACHE_CONTROL, HeaderMap, HeaderValue};
use reqwest::redirect::Policy;
use semver::Version;
#[cfg(target_os = "macos")]
use serde::Deserialize;
use url::{Host, Url};

#[cfg(any(target_os = "macos", target_os = "windows"))]
use crate::bundle::failure_text;
use crate::bundle::{AppBundle, CODESIGN, COMPILED_APP_VERSION, InstallBlocker, TrustPolicy};
use crate::channel::UpdateChannel;
use crate::download::{DownloadProgress, SignedArchive};
use crate::error::{IncompatibleMailbox, IoContext, UpdateError};
use crate::install::{StagedUpdate, create_staging_dir};
#[cfg(target_os = "linux")]
use crate::manifest::parse_linux_os_release;
#[cfg(target_os = "windows")]
use crate::manifest::parse_windows_ver_output;
use crate::manifest::{
    MacOsVersion, UpdateManifest, UpdateTarget, schema_signing_payload, signing_payload,
};
use crate::signature::UpdatePublicKey;

pub const DEFAULT_FEED_URL: &str =
    "https://github.com/minge0n/pigeon/releases/latest/download/latest.json";
pub const DEFAULT_ALPHA_FEED_URL: &str =
    "https://github.com/minge0n/pigeon/releases/download/alpha/latest.json";
/// The public half of the key that signs every official release. The packaging scripts read it from
/// this line. An app that shipped with it accepts no other key, so it must never change.
pub const DEFAULT_UPDATER_PUBLIC_KEY: &str = "cNmo7rAYgWp0Ixdwka0ykGT87D7H6LAzTkgMZJ13sIo=";
/// Where people download Pigeon by hand when it cannot replace itself.
pub const RELEASES_PAGE_URL: &str = "https://github.com/minge0n/pigeon/releases/latest";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Covers each read, not the whole download, so a slow connection can still finish.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REDIRECTS: usize = 10;
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct UpdaterConfig {
    pub stable_feed_url: String,
    pub alpha_feed_url: String,
    pub public_key: UpdatePublicKey,
    pub current_version: Version,
    /// The schema of the mailbox on disk. An app that cannot open it is not installed.
    pub mailbox_schema_version: i32,
    /// Bundle identifiers that an update may carry.
    pub trusted_bundle_ids: Vec<String>,
    /// The only Apple teams that may sign an update. When empty, any Apple team may.
    pub pinned_team_ids: Vec<String>,
    /// The `codesign` program that judges the new app.
    pub codesign: PathBuf,
    /// Accepts `http://` on a loopback address, for a feed served by a local test server.
    pub allow_http_loopback: bool,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Deserialize)]
struct UpdaterPlist {
    #[serde(rename = "PigeonUpdateFeedURL")]
    stable_feed_url: Option<String>,
    #[serde(rename = "PigeonAlphaUpdateFeedURL")]
    alpha_feed_url: Option<String>,
    #[serde(rename = "PigeonUpdaterPublicKey")]
    public_key: Option<String>,
    #[serde(rename = "PigeonTrustedTeamIDs", default)]
    pinned_team_ids: Vec<String>,
}

/// The version of the running app: `version_override`, else the one packaged into `bundle`, else the
/// one this program was compiled as. Only the bundle knows that a build is an alpha.
pub fn resolve_current_version(
    version_override: Option<&str>,
    bundle: Option<&AppBundle>,
) -> Result<Version, UpdateError> {
    match (version_override, bundle) {
        (Some(version), _) => parse_version(version),
        (None, Some(bundle)) => bundle.version(),
        (None, None) => parse_version(COMPILED_APP_VERSION),
    }
}

fn parse_version(text: &str) -> Result<Version, UpdateError> {
    Version::parse(text).map_err(|err| UpdateError::NotConfigured(format!("{text:?}: {err}")))
}

impl UpdaterConfig {
    /// Reads the version, the feeds and the trust settings for `bundle` (from `Info.plist` on
    /// macOS, or built-in defaults on Windows and Linux).
    pub fn from_bundle(
        bundle: &AppBundle,
        version_override: Option<&str>,
        mailbox_schema_version: i32,
        trusted_bundle_ids: &[&str],
    ) -> Result<Self, UpdateError> {
        #[cfg(target_os = "macos")]
        {
            let plist: UpdaterPlist = bundle.info_plist()?;
            let public_key = plist
                .public_key
                .as_deref()
                .unwrap_or(DEFAULT_UPDATER_PUBLIC_KEY)
                .parse()?;
            Ok(Self {
                stable_feed_url: plist
                    .stable_feed_url
                    .unwrap_or_else(|| DEFAULT_FEED_URL.to_string()),
                alpha_feed_url: plist
                    .alpha_feed_url
                    .unwrap_or_else(|| DEFAULT_ALPHA_FEED_URL.to_string()),
                public_key,
                current_version: resolve_current_version(version_override, Some(bundle))?,
                mailbox_schema_version,
                trusted_bundle_ids: trusted_bundle_ids.iter().map(ToString::to_string).collect(),
                pinned_team_ids: plist.pinned_team_ids,
                codesign: CODESIGN.into(),
                allow_http_loopback: false,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(Self {
                stable_feed_url: DEFAULT_FEED_URL.to_string(),
                alpha_feed_url: DEFAULT_ALPHA_FEED_URL.to_string(),
                public_key: DEFAULT_UPDATER_PUBLIC_KEY.parse()?,
                current_version: resolve_current_version(version_override, Some(bundle))?,
                mailbox_schema_version,
                trusted_bundle_ids: trusted_bundle_ids.iter().map(ToString::to_string).collect(),
                pinned_team_ids: Vec::new(),
                codesign: CODESIGN.into(),
                allow_http_loopback: false,
            })
        }
    }
}

/// A version to install whose signature already matched the trusted key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableUpdate {
    pub version: Version,
    pub notes: String,
    /// A prerelease build goes back to Stable. The version can be lower than the running one.
    pub is_channel_switch: bool,
    archive: SignedArchive,
}

impl AvailableUpdate {
    pub fn size_bytes(&self) -> u64 {
        self.archive.size_bytes
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheck {
    UpToDate,
    NeedsNewerMacOs {
        version: Version,
        minimum: MacOsVersion,
    },
    /// The running build stays, because the release could not open the local mailbox.
    IncompatibleMailbox(IncompatibleMailbox),
    Available(AvailableUpdate),
}

/// A manifest and its archive for this platform, signed with the trusted key.
struct SignedRelease {
    manifest: UpdateManifest,
    archive: SignedArchive,
}

/// Finds, downloads, verifies and installs new versions of one app bundle.
#[derive(Debug)]
pub struct Updater {
    config: UpdaterConfig,
    stable_feed_url: Url,
    alpha_feed_url: Url,
    installed: AppBundle,
    client: Client,
}

impl Updater {
    pub fn new(config: UpdaterConfig, installed: AppBundle) -> Result<Self, UpdateError> {
        let allow_http_loopback = config.allow_http_loopback;
        let stable_feed_url = parse_update_url(&config.stable_feed_url, allow_http_loopback)?;
        let alpha_feed_url = parse_update_url(&config.alpha_feed_url, allow_http_loopback)?;
        let redirects = Policy::custom(move |attempt| {
            if attempt.previous().len() > MAX_REDIRECTS {
                return attempt.error("too many redirects");
            }
            if !is_allowed_url(attempt.url(), allow_http_loopback) {
                let blocked = UpdateError::InsecureUrl(attempt.url().to_string());
                return attempt.error(blocked);
            }
            attempt.follow()
        });
        let client = Client::builder()
            .user_agent(format!("Pigeon/{}", config.current_version))
            .default_headers(HeaderMap::from_iter([(
                CACHE_CONTROL,
                HeaderValue::from_static("no-cache"),
            )]))
            .referer(false)
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .redirect(redirects)
            .build()
            .map_err(transport_error)?;
        Ok(Self {
            config,
            stable_feed_url,
            alpha_feed_url,
            installed,
            client,
        })
    }

    pub fn current_version(&self) -> &Version {
        &self.config.current_version
    }

    pub fn install_blocker(&self) -> Option<InstallBlocker> {
        self.installed.install_blocker()
    }

    /// Deletes what an interrupted update left next to the app.
    pub fn remove_leftovers(&self) -> Result<(), UpdateError> {
        self.installed.remove_leftovers()
    }

    /// Offers the highest version of `channel` that this platform can install.
    pub async fn check(&self, channel: UpdateChannel) -> Result<UpdateCheck, UpdateError> {
        let mut releases = self.fetch_releases(channel).await?;
        releases.sort_by(|a, b| b.manifest.version.cmp_precedence(&a.manifest.version));

        let mut unusable = None;
        for release in releases {
            match self.judge(release, channel).await? {
                available @ UpdateCheck::Available(_) => return Ok(available),
                UpdateCheck::UpToDate => {}
                reason => {
                    unusable.get_or_insert(reason);
                }
            }
        }
        Ok(unusable.unwrap_or(UpdateCheck::UpToDate))
    }

    /// The signed release of each feed that `channel` follows. A broken feed does not hide the
    /// other one.
    async fn fetch_releases(
        &self,
        channel: UpdateChannel,
    ) -> Result<Vec<SignedRelease>, UpdateError> {
        let stable = self.fetch_release(&self.stable_feed_url);
        let results = match channel {
            UpdateChannel::Stable => vec![stable.await],
            UpdateChannel::Alpha => {
                let alpha = self.fetch_release(&self.alpha_feed_url);
                let (alpha, stable) = tokio::join!(alpha, stable);
                vec![alpha, stable]
            }
        };

        let mut releases = Vec::new();
        let mut first_error = None;
        for result in results {
            match result {
                Ok(release) => releases.push(release),
                Err(err) => {
                    tracing::warn!(error = %err, ?channel, "an update feed gave no release");
                    first_error.get_or_insert(err);
                }
            }
        }
        match first_error {
            Some(err) if releases.is_empty() => Err(err),
            _ => Ok(releases),
        }
    }

    async fn judge(
        &self,
        release: SignedRelease,
        channel: UpdateChannel,
    ) -> Result<UpdateCheck, UpdateError> {
        let SignedRelease { manifest, archive } = release;
        let running = &self.config.current_version;
        if !channel.offers(&manifest.version, running) {
            return Ok(UpdateCheck::UpToDate);
        }

        if manifest.max_schema_version < self.config.mailbox_schema_version {
            return Ok(UpdateCheck::IncompatibleMailbox(IncompatibleMailbox {
                version: manifest.version,
                supported: manifest.max_schema_version,
                found: self.config.mailbox_schema_version,
            }));
        }

        #[cfg(target_os = "macos")]
        if let Some(minimum) = manifest.min_macos_version
            && run_blocking(running_macos_version).await? < minimum
        {
            return Ok(UpdateCheck::NeedsNewerMacOs {
                version: manifest.version,
                minimum,
            });
        }

        Ok(UpdateCheck::Available(AvailableUpdate {
            version: manifest.version,
            notes: manifest.notes,
            is_channel_switch: channel.leaves_prerelease(running),
            archive,
        }))
    }

    async fn fetch_release(&self, feed_url: &Url) -> Result<SignedRelease, UpdateError> {
        let manifest = self.fetch_manifest(feed_url).await?;
        let archive = self.signed_archive(&manifest)?;
        Ok(SignedRelease { manifest, archive })
    }

    async fn fetch_manifest(&self, feed_url: &Url) -> Result<UpdateManifest, UpdateError> {
        let mut response = self
            .client
            .get(feed_url.clone())
            .send()
            .await
            .map_err(transport_error)?;
        if !response.status().is_success() {
            return Err(UpdateError::HttpStatus(response.status().as_u16()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            if body.len() + chunk.len() > MAX_MANIFEST_BYTES {
                return Err(UpdateError::InvalidManifest("larger than 1 MiB".into()));
            }
            body.extend_from_slice(&chunk);
        }
        UpdateManifest::parse(&body)
    }

    fn signed_archive(&self, manifest: &UpdateManifest) -> Result<SignedArchive, UpdateError> {
        let (target, artifact) = UpdateTarget::for_this_build()
            .iter()
            .copied()
            .find_map(|target| Some((target, manifest.artifacts.get(target.name())?)))
            .ok_or_else(|| UpdateError::NoArtifact(manifest.version.clone()))?;
        let sha256 = artifact.sha256.parse()?;
        let payload = signing_payload(&manifest.version, target, sha256, artifact.size_bytes);
        self.config
            .public_key
            .verify(&payload, &artifact.ed25519_signature)?;
        let signed_max_schema_version = match (
            artifact.max_schema_version,
            artifact.max_schema_signature.as_deref(),
        ) {
            (Some(max_schema), Some(signature)) => {
                let schema_payload = schema_signing_payload(
                    &manifest.version,
                    target,
                    sha256,
                    artifact.size_bytes,
                    max_schema,
                );
                self.config.public_key.verify(&schema_payload, signature)?;
                Some(max_schema)
            }
            (Some(_), None) | (None, Some(_)) => return Err(UpdateError::SignatureMismatch),
            (None, None) => None,
        };
        Ok(SignedArchive {
            url: parse_update_url(&artifact.url, self.config.allow_http_loopback)?,
            sha256,
            size_bytes: artifact.size_bytes,
            signed_max_schema_version,
        })
    }

    /// Downloads `update`, checks its hash and code signature, and leaves the new app next to the
    /// installed one. Dropping the future deletes everything it wrote.
    pub async fn download_and_stage(
        &self,
        update: &AvailableUpdate,
        on_progress: impl Fn(DownloadProgress),
    ) -> Result<StagedUpdate, UpdateError> {
        if let Some(blocker) = self.install_blocker() {
            return Err(blocker.into());
        }
        let staging_dir = create_staging_dir(&self.installed)?;
        let archive = staging_dir.path().join("update.zip");
        update
            .archive
            .download(&self.client, &archive, on_progress)
            .await?;

        let version = update.version.clone();
        let current_version = self.config.current_version.clone();
        let is_channel_switch = update.is_channel_switch;
        let expected_archive_sha256 = update.archive.sha256;
        let signed_max_schema_version = update.archive.signed_max_schema_version;
        let mailbox_schema_version = self.config.mailbox_schema_version;
        let installed = self.installed.clone();
        let codesign = self.config.codesign.clone();
        let bundle_ids = self.config.trusted_bundle_ids.clone();
        let pinned_team_ids = self.config.pinned_team_ids.clone();
        run_blocking(move || {
            let trust = TrustPolicy {
                running: installed.code_identity(&codesign)?,
                codesign,
                bundle_ids,
                pinned_team_ids,
                expected_staged_sha256: None,
            };
            StagedUpdate::unpack(
                &archive,
                expected_archive_sha256,
                signed_max_schema_version,
                staging_dir,
                &version,
                &current_version,
                is_channel_switch,
                mailbox_schema_version,
                installed,
                trust,
            )
        })
        .await
    }
}

async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, UpdateError> + Send + 'static,
) -> Result<T, UpdateError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(std::io::Error::other)
        .while_doing("the update check stopped unexpectedly")?
}

#[cfg(target_os = "macos")]
fn running_macos_version() -> Result<MacOsVersion, UpdateError> {
    let output = Command::new("/usr/bin/sw_vers")
        .arg("-productVersion")
        .output()
        .while_doing("could not run sw_vers")?;
    let unreadable = |reason: String| UpdateError::Io {
        action: "could not read the macOS version",
        source: std::io::Error::other(reason),
    };
    if !output.status.success() {
        return Err(unreadable(failure_text(&output)));
    }
    String::from_utf8_lossy(&output.stdout)
        .parse()
        .map_err(unreadable)
}

pub fn running_os_version() -> Result<String, UpdateError> {
    #[cfg(target_os = "macos")]
    {
        running_macos_version().map(|version| format!("macOS {version}"))
    }
    #[cfg(target_os = "windows")]
    {
        let system_root = std::env::var_os("SystemRoot")
            .or_else(|| std::env::var_os("SYSTEMROOT"))
            .filter(|val| !val.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
        let cmd_exe = system_root.join("System32").join("cmd.exe");
        let output = Command::new(cmd_exe)
            .args(["/C", "ver"])
            .output()
            .while_doing("could not run cmd /C ver")?;
        if !output.status.success() {
            return Err(UpdateError::Io {
                action: "could not read the Windows version",
                source: std::io::Error::other(failure_text(&output)),
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let version = parse_windows_ver_output(&stdout).ok_or_else(|| UpdateError::Io {
            action: "could not parse the Windows version",
            source: std::io::Error::other(stdout.trim().to_string()),
        })?;
        Ok(format!("Windows {version}"))
    }
    #[cfg(target_os = "linux")]
    {
        let contents = std::fs::read_to_string("/etc/os-release")
            .while_doing("could not read /etc/os-release")?;
        parse_linux_os_release(&contents).ok_or_else(|| UpdateError::Io {
            action: "could not parse /etc/os-release",
            source: std::io::Error::other("missing PRETTY_NAME and ID fields"),
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        Ok(std::env::consts::OS.to_string())
    }
}

fn is_allowed_url(url: &Url, allow_http_loopback: bool) -> bool {
    let is_loopback = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(_)) | None => false,
    };
    url.scheme() == "https" || (allow_http_loopback && url.scheme() == "http" && is_loopback)
}

fn parse_update_url(raw: &str, allow_http_loopback: bool) -> Result<Url, UpdateError> {
    Url::parse(raw)
        .ok()
        .filter(|url| is_allowed_url(url, allow_http_loopback))
        .ok_or_else(|| UpdateError::InsecureUrl(raw.to_string()))
}

pub(crate) fn transport_error(err: reqwest::Error) -> UpdateError {
    let mut reason = err.to_string();
    let mut source = std::error::Error::source(&err);
    while let Some(cause) = source {
        reason = format!("{reason}: {cause}");
        source = cause.source();
    }
    if err.is_redirect() {
        return UpdateError::RedirectBlocked(reason);
    }
    UpdateError::Transport(reason)
}

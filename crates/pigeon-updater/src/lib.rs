#![forbid(unsafe_code)]

mod bundle;
mod channel;
mod download;
mod error;
mod install;
mod manifest;
mod relaunch;
mod signature;
mod updater;

pub use bundle::{AppBundle, InstallBlocker};
pub use channel::UpdateChannel;
pub use download::DownloadProgress;
pub use error::{IncompatibleMailbox, UpdateError};
pub use install::StagedUpdate;
pub use manifest::{
    MacOsVersion, Sha256Digest, UNMARKED_MAX_SCHEMA_VERSION, UpdateArtifact, UpdateManifest,
    UpdateTarget, parse_linux_os_release, parse_windows_ver_output, signing_payload,
};
pub use relaunch::relaunch_installed_app;
pub use signature::{ReleaseSigningKey, UpdatePublicKey};
pub use updater::{
    AvailableUpdate, DEFAULT_ALPHA_FEED_URL, DEFAULT_FEED_URL, DEFAULT_UPDATER_PUBLIC_KEY,
    RELEASES_PAGE_URL, UpdateCheck, Updater, UpdaterConfig, resolve_current_version,
    running_os_version,
};

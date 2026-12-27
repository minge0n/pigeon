use std::cmp::Ordering;

use semver::Version;
use serde::{Deserialize, Serialize};

/// Which releases a copy of Pigeon follows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateChannel {
    /// Releases from `v*` tags.
    #[default]
    Stable,
    /// The build of every commit on `main`, and every Stable release.
    Alpha,
}

impl UpdateChannel {
    /// The channel of a user who has not chosen one. A prerelease build stays on Alpha, because
    /// only the user may ask for the way back to Stable.
    pub fn default_for(version: &Version) -> Self {
        if version.pre.is_empty() {
            Self::Stable
        } else {
            Self::Alpha
        }
    }

    /// Only a prerelease build that follows Stable may go back to a lower version.
    pub(crate) fn offers(self, candidate: &Version, running: &Version) -> bool {
        match candidate.cmp_precedence(running) {
            Ordering::Greater => true,
            Ordering::Equal => false,
            Ordering::Less => self.leaves_prerelease(running) && candidate.pre.is_empty(),
        }
    }

    pub(crate) fn leaves_prerelease(self, running: &Version) -> bool {
        self == Self::Stable && !running.pre.is_empty()
    }
}

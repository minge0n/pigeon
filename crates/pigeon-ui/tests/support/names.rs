//! What Pigeon calls things on the system that runs the tests.

const fn for_host(mac: &'static str, windows: &'static str, linux: &'static str) -> &'static str {
    if cfg!(target_os = "macos") {
        mac
    } else if cfg!(target_os = "windows") {
        windows
    } else {
        linux
    }
}

pub const COMPUTER: &str = for_host("Mac", "PC", "computer");
/// The mark of a file that needs no download.
pub const ATTACHMENT_IS_HERE: &str = for_host(
    "attachment-on-this-mac",
    "attachment-on-this-pc",
    "attachment-on-this-computer",
);
pub const VAULT: &str = for_host(
    "Keychain",
    "Windows Credential Manager",
    "Secret Service keyring",
);
pub const UNLOCK_IT: &str = for_host("Unlock it", "Start its service", "Unlock it");
pub const CONTINUE_WITHOUT_VAULT: &str = for_host(
    "Continue Without Keychain",
    "Continue Without It",
    "Continue Without It",
);

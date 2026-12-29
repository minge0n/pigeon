//! What the host system calls the things that Pigeon talks about.

/// Whether an app has an icon that can show a number, and a sound of its own.
pub(crate) const HAS_BADGE_AND_SOUND: bool = cfg!(target_os = "macos");
/// Whether Pigeon can hand its notifications to the system.
pub(crate) const HAS_SYSTEM_NOTIFICATIONS: bool = !cfg!(target_os = "windows");

/// Words for one system. They are literals, so that `concat!` can put them into a sentence.
#[cfg(target_os = "macos")]
macro_rules! host {
    (computer) => {
        "Mac"
    };
    (continue_without_vault) => {
        "Continue Without Keychain"
    };
    (data_folder_example) => {
        "~/Library/Application Support/me.mingeon.pigeon"
    };
    (make_room_for_update) => {
        "Move Pigeon to the Applications folder"
    };
    (notification_center) => {
        "Notification Center"
    };
    (os) => {
        "macOS"
    };
    (preview_file) => {
        "Quick Look"
    };
    (reveal_file) => {
        "Show in Finder"
    };
    (system_vault) => {
        "system Keychain"
    };
    (unlock_it) => {
        "Unlock it"
    };
    (unlock_vault) => {
        "Unlock the Keychain"
    };
    (vault) => {
        "Keychain"
    };
    (vault_in_full) => {
        "macOS Keychain"
    };
}

#[cfg(target_os = "windows")]
macro_rules! host {
    (computer) => {
        "PC"
    };
    (continue_without_vault) => {
        "Continue Without It"
    };
    (data_folder_example) => {
        "C:\\Users\\you\\AppData\\Local\\me.mingeon.pigeon"
    };
    (make_room_for_update) => {
        "Move Pigeon to a folder that you can write to"
    };
    (notification_center) => {
        "Windows"
    };
    (os) => {
        "Windows"
    };
    (preview_file) => {
        "Open"
    };
    (reveal_file) => {
        "Show in File Explorer"
    };
    (system_vault) => {
        "Windows Credential Manager"
    };
    (unlock_it) => {
        "Start its service"
    };
    (unlock_vault) => {
        "Start the Credential Manager service"
    };
    (vault) => {
        "Windows Credential Manager"
    };
    (vault_in_full) => {
        "Windows Credential Manager"
    };
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
macro_rules! host {
    (computer) => {
        "computer"
    };
    (continue_without_vault) => {
        "Continue Without It"
    };
    (data_folder_example) => {
        "~/.local/share/me.mingeon.pigeon"
    };
    (make_room_for_update) => {
        "Move Pigeon to a folder that you can write to"
    };
    (notification_center) => {
        "System"
    };
    (os) => {
        "Linux"
    };
    (preview_file) => {
        "Open"
    };
    (reveal_file) => {
        "Show in Files"
    };
    (system_vault) => {
        "Secret Service keyring"
    };
    (unlock_it) => {
        "Unlock it"
    };
    (unlock_vault) => {
        "Unlock the Secret Service keyring"
    };
    (vault) => {
        "Secret Service keyring"
    };
    (vault_in_full) => {
        "Secret Service keyring"
    };
}

pub(crate) use host;

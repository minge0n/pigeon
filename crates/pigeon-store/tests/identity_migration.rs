use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
#[cfg(target_os = "macos")]
use std::process::Command;
use std::sync::Arc;

use chrono::{TimeZone, Utc};
use pigeon_core::app_identity::{
    DEFAULT_BUNDLE_ID, LEGACY_BUNDLE_IDS, TRUSTED_BUNDLE_IDS, keychain_service_for,
    locate_data_dir, migrate_data_dir,
};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, CalendarCapabilities, ProviderCapabilities, ProviderKind,
};
use pigeon_store::{
    CredentialVault, MacOsKeychainVault, MemoryCredentialVault, PimStore, StoreConfig,
    imap_password_key,
};
use tempfile::tempdir;

const OLD_ID: &str = "com.fastractive.pigeon";
const NEW_ID: &str = "me.mingeon.pigeon";

fn open_store(data_dir: &Path) -> PimStore {
    PimStore::open(
        StoreConfig::new(data_dir.join("pim.sqlite3"), data_dir.join("blobs")),
        Arc::new(MemoryCredentialVault::new()),
    )
    .expect("open store")
}

fn account() -> Account {
    Account {
        id: AccountId::new_v7(),
        provider: ProviderKind::ImapSmtpCalDav,
        primary_email: "min@example.com".to_string(),
        display_name: "Min".to_string(),
        accent_color_hex: 0x0078D4,
        mail_sync_cursor: Default::default(),
        mail_capabilities: ProviderCapabilities::imap_smtp_default(),
        cal_capabilities: CalendarCapabilities::caldav_default(),
        settings: AccountSettings::default(),
        created_at: Utc.timestamp_millis_opt(1_700_000_000_000).unwrap(),
    }
}

#[test]
fn a_default_build_uses_the_new_identifier_and_still_knows_the_old_one() {
    assert_eq!(DEFAULT_BUNDLE_ID, NEW_ID);
    assert_eq!(LEGACY_BUNDLE_IDS, [OLD_ID]);
    assert_eq!(TRUSTED_BUNDLE_IDS, [NEW_ID, OLD_ID]);
    assert_eq!(
        keychain_service_for(DEFAULT_BUNDLE_ID),
        "me.mingeon.pigeon.credentials"
    );

    #[cfg(target_os = "macos")]
    {
        let plist = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bundle/Info.plist");
        let packaged_id = Command::new("/usr/bin/plutil")
            .args(["-extract", "CFBundleIdentifier", "raw", "-o", "-"])
            .arg(plist)
            .output()
            .expect("run plutil");
        assert_eq!(String::from_utf8_lossy(&packaged_id.stdout).trim(), NEW_ID);
    }
}

#[test]
fn a_new_bundle_id_takes_over_mail_settings_and_env_and_keeps_the_old_folder() {
    let home = tempdir().expect("home");
    let old_dir = locate_data_dir(home.path(), OLD_ID);
    fs::create_dir_all(&old_dir).expect("old data folder");
    let old_store = open_store(&old_dir);
    let account = account();
    old_store.upsert_account(&account).expect("save account");
    let mail = old_store
        .blobs()
        .write_raw_eml(account.id, b"Subject: Hi\r\n\r\nHello")
        .expect("save mail");
    fs::write(old_dir.join("preferences.json"), "{\"density\":1}").expect("save preferences");
    fs::write(old_dir.join(".env"), "RUST_LOG=debug").expect("save .env");
    #[cfg(unix)]
    fs::set_permissions(old_dir.join(".env"), fs::Permissions::from_mode(0o600)).expect("chmod");
    let log_bytes = fs::metadata(old_dir.join("pim.sqlite3-wal")).expect("write-ahead log");
    assert!(log_bytes.len() > 0, "the account is only in the log so far");

    let new_dir = migrate_data_dir(home.path(), NEW_ID).expect("migrate");
    assert_eq!(new_dir, old_dir.with_file_name(NEW_ID));
    assert_eq!(locate_data_dir(home.path(), NEW_ID), new_dir);

    let new_store = open_store(&new_dir);
    assert_eq!(
        new_store.list_accounts().expect("accounts"),
        std::slice::from_ref(&account)
    );
    assert_eq!(
        new_store
            .blobs()
            .read_raw_eml(&mail.relpath, Some(&mail.sha256_hex))
            .expect("mail"),
        b"Subject: Hi\r\n\r\nHello"
    );
    assert_eq!(
        fs::read_to_string(new_dir.join("preferences.json")).expect("preferences"),
        "{\"density\":1}"
    );
    #[cfg(unix)]
    {
        let env_mode = fs::metadata(new_dir.join(".env"))
            .expect(".env")
            .permissions();
        assert_eq!(env_mode.mode() & 0o777, 0o600);
    }
    assert_eq!(old_store.list_accounts().expect("old accounts"), [account]);

    fs::write(new_dir.join("preferences.json"), "{\"density\":2}").expect("change preferences");
    migrate_data_dir(home.path(), NEW_ID).expect("second launch");
    assert_eq!(
        fs::read_to_string(new_dir.join("preferences.json")).expect("preferences"),
        "{\"density\":2}",
        "later launches never copy again"
    );
}

#[cfg(unix)]
#[test]
fn a_failed_migration_stays_on_the_old_folder_and_can_run_again() {
    let home = tempdir().expect("home");
    let old_dir = locate_data_dir(home.path(), OLD_ID);
    let support_dir = old_dir.parent().expect("data root").to_path_buf();
    fs::create_dir_all(old_dir.join("blobs")).expect("old data folder");
    fs::write(old_dir.join("pim.sqlite3"), "mail").expect("database");
    fs::write(old_dir.join("blobs/locked"), "body").expect("blob");
    let set_blob_mode = |mode| {
        fs::set_permissions(
            old_dir.join("blobs/locked"),
            fs::Permissions::from_mode(mode),
        )
        .expect("chmod")
    };

    set_blob_mode(0o000);
    migrate_data_dir(home.path(), NEW_ID).expect_err("one file cannot be read");
    assert_eq!(locate_data_dir(home.path(), NEW_ID), old_dir);
    assert_eq!(
        fs::read_dir(&support_dir).expect("list").count(),
        1,
        "no partial copy stays behind"
    );

    set_blob_mode(0o600);
    let new_dir = migrate_data_dir(home.path(), NEW_ID).expect("migrate");
    assert_eq!(
        fs::read_to_string(new_dir.join("blobs/locked")).expect("blob"),
        "body"
    );
}

#[test]
fn saved_passwords_move_to_the_new_keychain_service_on_first_use() {
    let keychain: Arc<keyring_core::CredentialStore> =
        keyring_core::mock::Store::new().expect("mock keychain");
    let old_vault = MacOsKeychainVault::for_bundle_id(keychain.clone(), OLD_ID);
    let new_vault = MacOsKeychainVault::for_bundle_id(keychain, NEW_ID);
    let key = imap_password_key(AccountId::new_v7());
    let password = |vault: &MacOsKeychainVault| {
        vault
            .get_password(&key)
            .expect("read keychain")
            .map(|password| password.to_string())
    };

    assert_eq!(password(&new_vault), None);
    old_vault.set_password(&key, "app-pw").expect("save");
    assert_eq!(password(&new_vault).as_deref(), Some("app-pw"));

    old_vault.delete_secret(&key).expect("delete the old copy");
    assert_eq!(
        password(&new_vault).as_deref(),
        Some("app-pw"),
        "the first read saved a copy under the new service"
    );

    old_vault.set_password(&key, "stale-pw").expect("save");
    assert_eq!(password(&new_vault).as_deref(), Some("app-pw"));
    new_vault.delete_secret(&key).expect("remove the account");
    assert_eq!(password(&new_vault), None);
    assert_eq!(password(&old_vault), None);
}

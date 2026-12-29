use std::path::PathBuf;

use pigeon_core::app_identity::ACTIVE_BUNDLE_ID;
use pigeon_core::ical::Tz;
use pigeon_ui::PigeonEnv;
use pigeon_ui::env_file::{
    EnvValueSource, ManagedEnvError, ManagedEnvKey, parse_dotenv, update_managed_dotenv_file,
};
use tempfile::TempDir;

#[test]
fn parses_quotes_export_prefix_and_comments() {
    let parsed = parse_dotenv(
        "# comment\n\
         export PIGEON_DATA_DIR=\"/tmp/pigeon data\"\n\
         RUST_LOG='info,pigeon_connector=debug' # inline\n\
         PIGEON_MEMORY_VAULT=1 # inline\n\
         NOT VALID=1\n\
         EMPTY=\n",
    );
    let expected = [
        ("PIGEON_DATA_DIR", "/tmp/pigeon data"),
        ("RUST_LOG", "info,pigeon_connector=debug"),
        ("PIGEON_MEMORY_VAULT", "1"),
        ("EMPTY", ""),
    ]
    .map(|(key, value)| (key.to_string(), value.to_string()));
    assert_eq!(parsed, expected);
}

#[test]
fn process_values_win_and_files_fill_blanks_in_order() {
    let dir = TempDir::new().expect("tempdir");
    let first = dir.path().join("first.env");
    let second = dir.path().join("second.env");
    std::fs::write(&first, "RUST_LOG=from-first\nTZ=from-first\n").expect("write first");
    std::fs::write(&second, "TZ=from-second\nPIGEON_MEMORY_VAULT=true\n").expect("write second");

    let mut env = PigeonEnv::from_pairs([("RUST_LOG", "from-process"), ("TZ", "  ")]);
    assert!(env.merge_file(&first).expect("merge first"));
    assert!(env.merge_file(&second).expect("merge second"));
    assert!(
        !env.merge_file(&dir.path().join("absent.env"))
            .expect("a missing file is fine")
    );

    assert_eq!(env.get("RUST_LOG"), Some("from-process"));
    assert_eq!(env.get("TZ"), Some("from-first"));
    assert!(env.keeps_secrets_in_memory());
}

#[test]
fn data_dir_prefers_the_pigeon_key_then_the_legacy_key_then_home() {
    let home = PigeonEnv::from_pairs([("HOME", "/home/me")]);
    let default_dir = PathBuf::from("/home/me/Library/Application Support").join(ACTIVE_BUNDLE_ID);
    assert_eq!(home.data_dir(), default_dir);
    assert_eq!(
        home.display_path(&default_dir),
        format!("~/Library/Application Support/{ACTIVE_BUNDLE_ID}")
    );

    let legacy = PigeonEnv::from_pairs([("HOME", "/home/me"), ("GPUI_MAIL_DATA_DIR", "/old")]);
    assert_eq!(legacy.data_dir(), PathBuf::from("/old"));
    let both = PigeonEnv::from_pairs([("PIGEON_DATA_DIR", "/new"), ("GPUI_MAIL_DATA_DIR", "/old")]);
    assert_eq!(both.data_dir(), PathBuf::from("/new"));
}

#[test]
fn atomic_dotenv_writer_preserves_comments_quotes_special_chars_and_blocks_injection() {
    let dir = TempDir::new().expect("tempdir");
    let nested_dir = dir.path().join("private-config");
    let env_path = nested_dir.join(".env");

    std::fs::create_dir_all(&nested_dir).expect("mkdir");
    std::fs::write(
        &env_path,
        "# User notes\n\
         \n\
         UNKNOWN_CUSTOM_KEY=keep-me\n\
         export RUST_LOG=warn\n\
         PIGEON_MEMORY_VAULT=0\n",
    )
    .expect("seed .env");

    let injection_err = update_managed_dotenv_file(
        &env_path,
        &[(
            ManagedEnvKey::GoogleClientId,
            Some("valid-id\nPIGEON_MEMORY_VAULT=1".to_string()),
        )],
    )
    .expect_err("newline injection must be rejected");
    assert!(matches!(
        injection_err,
        ManagedEnvError::InvalidControlChars {
            key: ManagedEnvKey::GoogleClientId
        }
    ));

    let nul_err = update_managed_dotenv_file(
        &env_path,
        &[(ManagedEnvKey::RustLog, Some("info\0debug".to_string()))],
    )
    .expect_err("NUL injection must be rejected");
    assert!(matches!(
        nul_err,
        ManagedEnvError::InvalidControlChars {
            key: ManagedEnvKey::RustLog
        }
    ));

    let bad_url = update_managed_dotenv_file(
        &env_path,
        &[(
            ManagedEnvKey::UpdateFeedUrl,
            Some("http://insecure.example.com/feed.json".to_string()),
        )],
    )
    .expect_err("non-HTTPS update feed must be rejected");
    assert!(matches!(
        bad_url,
        ManagedEnvError::InvalidValue {
            key: ManagedEnvKey::UpdateFeedUrl,
            ..
        }
    ));

    update_managed_dotenv_file(
        &env_path,
        &[
            (
                ManagedEnvKey::RustLog,
                Some("info,pigeon=debug".to_string()),
            ),
            (ManagedEnvKey::MemoryVault, Some("true".to_string())),
            (
                ManagedEnvKey::GoogleClientId,
                Some("id with spaces # not comment".to_string()),
            ),
            (
                ManagedEnvKey::GoogleClientSecret,
                Some(r#"sec"ret\with\slashes"#.to_string()),
            ),
            (ManagedEnvKey::TimeZone, Some("Asia/Seoul".to_string())),
        ],
    )
    .expect("write managed updates");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&env_path)
            .expect("stat .env")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, ".env must have 0600 permissions");
    }

    let raw = std::fs::read_to_string(&env_path).expect("read written .env");
    assert!(raw.contains("# User notes"));
    assert!(raw.contains("UNKNOWN_CUSTOM_KEY=keep-me"));

    let parsed: std::collections::HashMap<_, _> = parse_dotenv(&raw).into_iter().collect();
    assert_eq!(
        parsed.get("UNKNOWN_CUSTOM_KEY").map(String::as_str),
        Some("keep-me")
    );
    assert_eq!(
        parsed.get("RUST_LOG").map(String::as_str),
        Some("info,pigeon=debug")
    );
    assert_eq!(
        parsed.get("PIGEON_MEMORY_VAULT").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        parsed.get("PIGEON_GOOGLE_CLIENT_ID").map(String::as_str),
        Some("id with spaces # not comment")
    );
    assert_eq!(
        parsed
            .get("PIGEON_GOOGLE_CLIENT_SECRET")
            .map(String::as_str),
        Some(r#"sec"ret\with\slashes"#)
    );
    assert_eq!(parsed.get("TZ").map(String::as_str), Some("Asia/Seoul"));

    // Setting a key to None or blank removes it cleanly while leaving unknown keys intact.
    update_managed_dotenv_file(
        &env_path,
        &[
            (ManagedEnvKey::GoogleClientSecret, None),
            (ManagedEnvKey::TimeZone, Some("   ".to_string())),
        ],
    )
    .expect("remove managed keys");
    let after_remove = std::fs::read_to_string(&env_path).expect("read after remove");
    assert!(!after_remove.contains("PIGEON_GOOGLE_CLIENT_SECRET"));
    assert!(!after_remove.contains("TZ="));
    assert!(after_remove.contains("UNKNOWN_CUSTOM_KEY=keep-me"));
}

#[test]
fn bootstrap_redirect_precedence_and_oauth_tz_resolution_from_data_dir_dotenv() {
    let dir = TempDir::new().expect("tempdir");
    let fake_home = dir.path().join("home");
    let custom_data_dir = dir.path().join("custom-profile");
    let cwd_env = dir.path().join("cwd.env");

    let base = PigeonEnv::from_pairs([
        ("HOME", fake_home.to_str().expect("home str")),
        ("RUST_LOG", "trace"),
    ]);
    let bootstrap_env_path = base.default_data_dir_env_path();
    let custom_env_path = custom_data_dir.join(".env");

    update_managed_dotenv_file(
        &bootstrap_env_path,
        &[
            (
                ManagedEnvKey::DataDir,
                Some(custom_data_dir.to_string_lossy().into_owned()),
            ),
            (ManagedEnvKey::TimeZone, Some("UTC".to_string())),
        ],
    )
    .expect("write bootstrap .env");

    update_managed_dotenv_file(
        &custom_env_path,
        &[
            (
                ManagedEnvKey::GoogleClientId,
                Some("data-dir-google-id".to_string()),
            ),
            (
                ManagedEnvKey::GoogleClientSecret,
                Some("data-dir-google-secret".to_string()),
            ),
            (
                ManagedEnvKey::MicrosoftClientId,
                Some("data-dir-ms-id".to_string()),
            ),
            (
                ManagedEnvKey::MicrosoftClientSecret,
                Some("data-dir-ms-secret".to_string()),
            ),
            (ManagedEnvKey::RustLog, Some("debug".to_string())),
            (ManagedEnvKey::TimeZone, Some("Asia/Seoul".to_string())),
        ],
    )
    .expect("write custom data_dir .env");

    std::fs::write(&cwd_env, "PIGEON_MEMORY_VAULT=1\n").expect("write cwd .env");

    let mut env = base;
    assert!(
        env.merge_file_with_source(&cwd_env, EnvValueSource::WorkingDirDotEnv)
            .expect("merge cwd .env")
    );
    env.merge_managed_files().expect("merge managed files");

    assert_eq!(env.data_dir(), custom_data_dir);
    assert_eq!(
        env.source_of(ManagedEnvKey::DataDir),
        EnvValueSource::ManagedEnvFile
    );
    assert_eq!(
        env.source_of(ManagedEnvKey::RustLog),
        EnvValueSource::ProcessEnv
    );
    assert_eq!(env.get("RUST_LOG"), Some("trace"));
    assert_eq!(
        env.source_of(ManagedEnvKey::MemoryVault),
        EnvValueSource::WorkingDirDotEnv
    );
    assert_eq!(
        env.source_of(ManagedEnvKey::GoogleClientId),
        EnvValueSource::ManagedEnvFile
    );
    assert_eq!(env.display_timezone(None), Tz::Asia__Seoul);

    let google = env.google_oauth_client().expect("google oauth client");
    assert_eq!(google.client_id, "data-dir-google-id");
    assert_eq!(
        google.client_secret.as_deref(),
        Some("data-dir-google-secret")
    );

    let microsoft = env
        .microsoft_oauth_client()
        .expect("microsoft oauth client");
    assert_eq!(microsoft.client_id, "data-dir-ms-id");
    assert_eq!(
        microsoft.client_secret.as_deref(),
        Some("data-dir-ms-secret")
    );

    let entries = env.managed_entries();
    let rust_log_entry = entries
        .iter()
        .find(|e| e.key == ManagedEnvKey::RustLog)
        .expect("RUST_LOG entry");
    assert_eq!(rust_log_entry.effective_value.as_deref(), Some("trace"));
    assert_eq!(rust_log_entry.source, EnvValueSource::ProcessEnv);
    assert_eq!(rust_log_entry.managed_file_value.as_deref(), Some("debug"));

    let secret_entry = entries
        .iter()
        .find(|e| e.key == ManagedEnvKey::GoogleClientSecret)
        .expect("GoogleClientSecret entry");
    let debug_repr = format!("{secret_entry:?}");
    assert!(!debug_repr.contains("data-dir-google-secret"));
    assert!(debug_repr.contains("[REDACTED]"));

    // Saving through PigeonEnv writes DataDir to bootstrap .env and other keys to active .env.
    let reloaded = env
        .save_managed_updates(&[(
            ManagedEnvKey::MicrosoftClientId,
            Some("updated-ms-id".to_string()),
        )])
        .expect("save and reload");
    assert_eq!(
        reloaded
            .microsoft_oauth_client()
            .expect("reloaded ms")
            .client_id,
        "updated-ms-id"
    );
    assert_eq!(reloaded.get("RUST_LOG"), Some("trace"));
    assert_eq!(
        reloaded.source_of(ManagedEnvKey::MemoryVault),
        EnvValueSource::WorkingDirDotEnv
    );
}

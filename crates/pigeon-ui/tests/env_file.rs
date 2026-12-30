use std::path::{Path, PathBuf};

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
    let in_home = if cfg!(target_os = "macos") {
        ["Library", "Application Support"]
    } else if cfg!(target_os = "windows") {
        ["AppData", "Local"]
    } else {
        [".local", "share"]
    };
    let default_dir: PathBuf = ["/home/me", in_home[0], in_home[1], ACTIVE_BUNDLE_ID]
        .iter()
        .collect();
    assert_eq!(home.data_dir(), default_dir);
    let shown = home.display_path(&default_dir);
    let shown: Vec<_> = Path::new(&shown).iter().collect();
    assert_eq!(shown, ["~", in_home[0], in_home[1], ACTIVE_BUNDLE_ID]);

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

/// Values belong to the folder that the next launch reads, not to the one that is being left.
#[test]
fn a_new_data_folder_takes_what_is_saved_with_it() {
    let dir = TempDir::new().expect("tempdir");
    let folder = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let home = folder("home");
    let env = PigeonEnv::from_pairs([("HOME", home.as_str())]);
    let (first, second) = (folder("first"), folder("second"));

    let env = env
        .save_managed_updates(&[(ManagedEnvKey::DataDir, Some(first))])
        .expect("choose the first folder");
    let env = env
        .save_managed_updates(&[
            (ManagedEnvKey::MemoryVault, Some("1".to_string())),
            (ManagedEnvKey::DataDir, Some(second.clone())),
        ])
        .expect("choose the second folder");
    assert_eq!(env.data_dir(), PathBuf::from(&second));
    assert!(env.keeps_secrets_in_memory());

    let env = env
        .save_managed_updates(&[(ManagedEnvKey::DataDir, None)])
        .expect("go back to the default folder");
    assert_eq!(env.data_dir(), env.default_data_dir());
    assert!(!env.keeps_secrets_in_memory());
}

#[test]
fn a_cleared_value_does_not_come_back_from_another_file_or_name() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home").to_string_lossy().into_owned();
    let chosen = dir.path().join("chosen").to_string_lossy().into_owned();
    let env = PigeonEnv::from_pairs([("HOME", home.as_str())]);
    let bootstrap = env.default_data_dir_env_path();
    std::fs::create_dir_all(bootstrap.parent().expect("a folder")).expect("mkdir");
    std::fs::write(
        &bootstrap,
        format!("GPUI_MAIL_DATA_DIR={chosen}\nGPUI_MAIL_MEMORY_VAULT=1\nTZ=UTC\n"),
    )
    .expect("an old file");
    let env = env.reloaded().expect("read");
    assert_eq!(env.data_dir(), PathBuf::from(&chosen));
    assert!(env.keeps_secrets_in_memory());

    let env = env
        .save_managed_updates(&[
            (ManagedEnvKey::MemoryVault, None),
            (ManagedEnvKey::TimeZone, None),
        ])
        .expect("clear");
    assert!(!env.keeps_secrets_in_memory());
    assert_eq!(
        env.source_of(ManagedEnvKey::TimeZone),
        EnvValueSource::Unset
    );
    let env = env
        .save_managed_updates(&[(ManagedEnvKey::DataDir, None)])
        .expect("clear the folder");
    assert_eq!(env.data_dir(), env.default_data_dir());
}

/// `lines` in the managed file of a new home folder.
fn env_with_file(lines: &str) -> (TempDir, PigeonEnv) {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().to_string_lossy().into_owned();
    let env = PigeonEnv::from_pairs([("HOME", home.as_str())]);
    let file = env.data_dir_env_path();
    std::fs::create_dir_all(file.parent().expect("a folder")).expect("mkdir");
    std::fs::write(&file, lines).expect("write");
    let env = env.reloaded().expect("read");
    (dir, env)
}

fn google_client(env: &PigeonEnv) -> (String, Option<String>) {
    let client = env.google_oauth_client().expect("a client");
    (client.client_id, client.client_secret)
}

/// Before one client signed in to both Gmail and Google Calendar, the calendar had its own names.
#[test]
fn the_names_of_the_google_calendar_client_still_count() {
    let (_home, env) = env_with_file(
        "PIGEON_GOOGLE_CALENDAR_CLIENT_ID=old-id\nPIGEON_GOOGLE_CALENDAR_CLIENT_SECRET=old-secret\n",
    );
    let shown = |env: &PigeonEnv, key| {
        let mut entries = env.managed_entries().into_iter();
        let entry = entries.find(|entry| entry.key == key).expect("an entry");
        (entry.managed_file_value, entry.source)
    };
    for (key, value) in [
        (ManagedEnvKey::GoogleClientId, "old-id"),
        (ManagedEnvKey::GoogleClientSecret, "old-secret"),
    ] {
        let expected = (Some(value.to_string()), EnvValueSource::ManagedEnvFile);
        assert_eq!(shown(&env, key), expected);
    }

    let env = env
        .save_managed_updates(&[(ManagedEnvKey::GoogleClientId, Some("new-id".to_string()))])
        .expect("save");
    let file = std::fs::read_to_string(env.data_dir_env_path()).expect("read");
    assert_eq!(
        file,
        "PIGEON_GOOGLE_CLIENT_ID=\"new-id\"\nPIGEON_GOOGLE_CALENDAR_CLIENT_SECRET=old-secret\n"
    );
    assert_eq!(
        google_client(&env),
        ("new-id".to_string(), Some("old-secret".to_string()))
    );
}

#[test]
fn any_save_removes_what_a_current_name_overrides() {
    let (_home, env) = env_with_file(
        "# Mine\n\
         PIGEON_GOOGLE_CALENDAR_CLIENT_ID=old-id\n\
         PIGEON_GOOGLE_CLIENT_ID=new-id\n\
         PIGEON_GOOGLE_CLIENT_SECRET=new-secret\n\
         export PIGEON_GOOGLE_CALENDAR_CLIENT_SECRET=old-secret\n",
    );
    let client = ("new-id".to_string(), Some("new-secret".to_string()));
    assert_eq!(google_client(&env), client);
    assert_eq!(
        env.effective_value(ManagedEnvKey::GoogleClientId)
            .as_deref(),
        Some("new-id")
    );

    let env = env
        .save_managed_updates(&[(ManagedEnvKey::TimeZone, Some("UTC".to_string()))])
        .expect("save");
    let file = std::fs::read_to_string(env.data_dir_env_path()).expect("read");
    assert_eq!(
        file,
        "# Mine\nPIGEON_GOOGLE_CLIENT_ID=new-id\nPIGEON_GOOGLE_CLIENT_SECRET=new-secret\nTZ=\"UTC\"\n"
    );
    assert_eq!(google_client(&env), client);
}

/// Without a current ID, the sign-in uses the old ID with the old secret.
#[test]
fn a_save_never_takes_a_client_apart() {
    for lines in [
        "PIGEON_GOOGLE_CLIENT_SECRET=other\n\
         PIGEON_GOOGLE_CALENDAR_CLIENT_ID=old-id\n\
         PIGEON_GOOGLE_CALENDAR_CLIENT_SECRET=old-secret\n",
        "PIGEON_GOOGLE_CLIENT_ID=\n\
         PIGEON_GOOGLE_CALENDAR_CLIENT_ID=old-id\n\
         PIGEON_GOOGLE_CALENDAR_CLIENT_SECRET=old-secret\n",
    ] {
        let (_home, env) = env_with_file(lines);
        let before = google_client(&env);
        let env = env
            .save_managed_updates(&[(ManagedEnvKey::TimeZone, Some("UTC".to_string()))])
            .expect("save");
        assert_eq!(google_client(&env), before);
        assert_eq!(before.1.as_deref(), Some("old-secret"));
        let secret = ManagedEnvKey::GoogleClientSecret;
        assert_eq!(env.effective_value(secret), before.1);
        let mut entries = env.managed_entries().into_iter();
        let shown = entries.find(|entry| entry.key == secret).expect("an entry");
        assert_eq!(shown.managed_file_value, before.1);
    }
}

/// The bootstrap file of another profile is neither shown nor changed.
#[test]
fn a_folder_from_the_shell_keeps_to_its_own_file() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home").to_string_lossy().into_owned();
    let chosen = dir.path().join("chosen").to_string_lossy().into_owned();
    let env = PigeonEnv::from_pairs([
        ("HOME", home.as_str()),
        ("PIGEON_DATA_DIR", chosen.as_str()),
    ]);
    let bootstrap = env.default_data_dir_env_path();
    update_managed_dotenv_file(
        &bootstrap,
        &[(ManagedEnvKey::TimeZone, Some("UTC".to_string()))],
    )
    .expect("another profile");
    let shown = env.managed_entries().into_iter();
    assert!(shown.into_iter().all(|it| it.managed_file_value.is_none()));

    env.save_managed_updates(&[(ManagedEnvKey::TimeZone, None)])
        .expect("clear");
    let untouched = std::fs::read_to_string(&bootstrap).expect("read");
    assert_eq!(untouched, "TZ=\"UTC\"\n");
}

#[test]
fn a_data_folder_is_an_absolute_path() {
    let env = PigeonEnv::from_pairs([("HOME", "/home/me")]);
    assert_eq!(env.expand_home("~/Mail"), "/home/me/Mail");
    assert_eq!(env.expand_home("~other/Mail"), "~other/Mail");
    assert!(matches!(
        ManagedEnvKey::DataDir.validate_value("Mail"),
        Err(ManagedEnvError::InvalidValue { .. })
    ));
}

#[test]
fn debug_output_redacts_secret_env_values() {
    let dir = TempDir::new().expect("tempdir");
    let dotenv_path = dir.path().join(".env");
    std::fs::write(
        &dotenv_path,
        "PIGEON_MICROSOFT_CLIENT_SECRET=ms-dotenv-secret\nCUSTOM_CLIENT_SECRET=custom-secret\n",
    )
    .expect("write dotenv");

    let mut env = PigeonEnv::from_pairs([
        ("PIGEON_GOOGLE_CLIENT_ID", "google-client-id"),
        ("PIGEON_GOOGLE_CLIENT_SECRET", "google-process-secret"),
        (
            "PIGEON_GOOGLE_CALENDAR_CLIENT_SECRET",
            "google-cal-process-secret",
        ),
        ("RUST_LOG", "info"),
    ]);
    env.merge_file(&dotenv_path).expect("merge dotenv");

    let debug_output = format!("{env:?}");
    assert!(debug_output.contains("[REDACTED]"));
    assert!(debug_output.contains("google-client-id"));
    assert!(debug_output.contains("info"));
    assert!(!debug_output.contains("google-process-secret"));
    assert!(!debug_output.contains("google-cal-process-secret"));
    assert!(!debug_output.contains("ms-dotenv-secret"));
    assert!(!debug_output.contains("custom-secret"));
}

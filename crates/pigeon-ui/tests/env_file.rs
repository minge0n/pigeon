use std::path::PathBuf;

use pigeon_core::app_identity::ACTIVE_BUNDLE_ID;
use pigeon_ui::PigeonEnv;
use pigeon_ui::env_file::parse_dotenv;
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

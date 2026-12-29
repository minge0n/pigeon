use std::sync::Arc;

use pigeon_core::email_ast::{EmailAst, EmailBlock, InlineSpan, InlineStyle};
use pigeon_core::model::{AccountId, MessageId};
use pigeon_store::blobs::{BlobStore, RenderedHtmlKind};
use pigeon_store::keychain::{
    ChunkedCredentialVault, CredentialVault, KeyringCredentialVault, MAX_CHUNKED_SECRET_BYTES,
    MacOsKeychainVault, MemoryCredentialVault, caldav_oauth_key, caldav_password_key,
    imap_password_key, microsoft_oauth_key,
};
use pigeon_store::{PimStore, StoreConfig, StoreError, StoreResult};
use serde::{Deserialize, Serialize};
use tempfile::tempdir;
use zeroize::Zeroizing;

#[test]
fn zstd_eml_blob_round_trips_and_verifies_sha256() {
    let dir = tempdir().expect("tempdir");
    let blobs = BlobStore::new(dir.path().join("blobs")).expect("create blob store");
    let account_id = AccountId::new_v7();
    let raw = b"From: alice@example.com\r\nSubject: Test\r\n\r\nHello compressed world!\r\n";

    let stored = blobs.write_raw_eml(account_id, raw).expect("write eml");
    assert!(stored.relpath.ends_with(".eml.zst"));
    assert_eq!(stored.raw_len, raw.len() as u64);
    assert_eq!(stored.sha256_hex.len(), 64);

    let disk_bytes = std::fs::read(blobs.resolve_path(&stored.relpath).expect("resolve"))
        .expect("read compressed");
    assert_ne!(disk_bytes, raw, "eml must be zstd compressed on disk");

    let decoded = blobs
        .read_raw_eml(&stored.relpath, Some(&stored.sha256_hex))
        .expect("read eml");
    assert_eq!(decoded, raw);

    let bad_checksum = blobs.read_raw_eml(&stored.relpath, Some("0".repeat(64).as_str()));
    assert!(bad_checksum.is_err(), "corrupted checksum must fail");
}

#[test]
fn rendered_ast_html_ics_and_nfc_attachment_round_trip() {
    let dir = tempdir().expect("tempdir");
    let blobs = BlobStore::new(dir.path().join("blobs")).expect("create blob store");
    let account_id = AccountId::new_v7();
    let message_id = MessageId::new_v7();

    let ast = EmailAst {
        calendar_banner: None,
        blocks: vec![EmailBlock::Paragraph {
            spans: vec![InlineSpan::Text {
                text: "안녕하세요".to_string(),
                style: InlineStyle::default(),
            }],
        }],
        remote_image_urls: Vec::new(),
        cid_references: Vec::new(),
        stripped_tracker_count: 0,
        requires_webview_fallback: false,
        fallback_reasons: Vec::new(),
        novel_snippet: "안녕하세요".to_string(),
        plain_search_text: "안녕하세요".to_string(),
        sanitized_html: Some("<p>안녕하세요</p>".to_string()),
    };

    let ast_rel = blobs
        .write_email_ast(account_id, message_id, &ast)
        .expect("write ast");
    assert!(ast_rel.ends_with(".ast.json"));
    assert_eq!(blobs.read_email_ast(&ast_rel).expect("read ast"), ast);

    let html_rel = blobs
        .write_rendered_html(
            account_id,
            message_id,
            RenderedHtmlKind::Novel,
            "<p>Hello</p>",
        )
        .expect("write html");
    assert!(html_rel.ends_with(".novel.html"));
    assert_eq!(
        blobs.read_rendered_html(&html_rel).expect("read html"),
        "<p>Hello</p>"
    );

    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nX-CUSTOM-PROP:preserve-me\r\nEND:VCALENDAR\r\n";
    let stored_ics = blobs.write_ics(account_id, ics).expect("write ics");
    assert!(stored_ics.relpath.ends_with(".ics"));
    assert_eq!(
        blobs
            .read_ics(&stored_ics.relpath, Some(&stored_ics.sha256_hex))
            .expect("read ics"),
        ics
    );

    // NFD decomposed Hangul "회의록.pdf" -> NFC normalized filename on disk.
    let nfd_filename = "\u{1112}\u{116C}\u{110B}\u{1174}\u{1105}\u{1169}\u{11A8}.pdf";
    let payload = b"%PDF-1.7 mock content";
    let stored_att = blobs
        .write_attachment(account_id, nfd_filename, payload)
        .expect("write attachment");
    assert!(stored_att.relpath.ends_with("/회의록.pdf"));
    assert_eq!(
        blobs
            .read_attachment(&stored_att.relpath, Some(&stored_att.sha256_hex))
            .expect("read attachment"),
        payload
    );

    assert!(blobs.resolve_path("../escape.txt").is_err());
    assert!(blobs.resolve_path("/etc/passwd").is_err());
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct TestCredential {
    username: String,
    password: String,
}

#[test]
fn memory_and_keyring_core_vaults_round_trip_and_redact_debug() {
    let account_id = AccountId::new_v7();
    let json_key = caldav_password_key(account_id);
    let imap_key = imap_password_key(account_id);

    let mem = MemoryCredentialVault::new();
    assert_eq!(mem.get_secret(&json_key).expect("missing"), None);

    let credential = TestCredential {
        username: "secret-user-xyz".to_string(),
        password: "secret-password-abc".to_string(),
    };
    mem.set_json(&json_key, &credential)
        .expect("store credential json");
    let loaded: Option<TestCredential> = mem.get_json(&json_key).expect("load credential json");
    assert_eq!(loaded.as_ref(), Some(&credential));

    mem.set_password(&imap_key, "app-specific-pw-123")
        .expect("store pw");
    let pw = mem
        .get_password(&imap_key)
        .expect("load pw")
        .expect("present");
    assert_eq!(pw.as_str(), "app-specific-pw-123");

    let debug_repr = format!("{mem:?}");
    assert!(!debug_repr.contains("secret-user-xyz"));
    assert!(!debug_repr.contains("app-specific-pw-123"));

    mem.delete_secret(&imap_key).expect("delete pw");
    assert_eq!(mem.get_password(&imap_key).expect("deleted"), None);
    mem.delete_secret(&imap_key).expect("idempotent delete");

    // Exercise the keyring-core Entry::new_in_store code path via keyring_core::mock::Store
    // without touching macOS login Keychain UI prompts.
    let mock_store: Arc<keyring_core::CredentialStore> =
        keyring_core::mock::Store::new().expect("create mock keyring store");
    let vault = MacOsKeychainVault::for_bundle_id(mock_store, "me.mingeon.pigeon");
    assert_eq!(vault.service(), "me.mingeon.pigeon.credentials");
    vault
        .set_password(&imap_key, "mock-keychain-secret")
        .expect("set in keyring_core store");
    assert_eq!(
        vault
            .get_password(&imap_key)
            .expect("get from keyring_core store")
            .expect("present")
            .as_str(),
        "mock-keychain-secret"
    );
    vault
        .delete_secret(&imap_key)
        .expect("delete in keyring_core store");
    assert_eq!(vault.get_password(&imap_key).expect("after delete"), None);
}

#[test]
fn keyring_credential_vault_cascades_caldav_oauth_deletion_and_redacts_debug() {
    let mock_store: Arc<keyring_core::CredentialStore> =
        keyring_core::mock::Store::new().expect("create mock keyring store");
    let vault = KeyringCredentialVault::for_bundle_id(mock_store, "me.mingeon.pigeon");
    let account_id = AccountId::new_v7();
    let bare_key = account_id.to_string();
    let oauth_key = caldav_oauth_key(account_id);

    vault
        .set_password(&bare_key, "top-secret-password")
        .expect("store bare");
    vault
        .set_password(&oauth_key, "top-secret-oauth-token")
        .expect("store oauth");

    let debug_repr = format!("{vault:?}");
    assert!(!debug_repr.contains("top-secret-password"));
    assert!(!debug_repr.contains("top-secret-oauth-token"));

    vault.delete_secret(&bare_key).expect("cascade delete");
    assert_eq!(vault.get_password(&bare_key).expect("bare gone"), None);
    assert_eq!(vault.get_password(&oauth_key).expect("oauth gone"), None);
}

#[derive(Debug, Default)]
struct CappedMemoryVault {
    inner: MemoryCredentialVault,
    max_entry_bytes: usize,
}

impl CappedMemoryVault {
    fn new(max_entry_bytes: usize) -> Self {
        Self {
            inner: MemoryCredentialVault::new(),
            max_entry_bytes,
        }
    }
}

impl CredentialVault for CappedMemoryVault {
    fn set_secret(&self, account_key: &str, secret: &[u8]) -> StoreResult<()> {
        if secret.len() > self.max_entry_bytes {
            return Err(StoreError::Keychain(format!(
                "entry {account_key} exceeds {} bytes",
                self.max_entry_bytes
            )));
        }
        self.inner.set_secret(account_key, secret)
    }

    fn get_secret(&self, account_key: &str) -> StoreResult<Option<Zeroizing<Vec<u8>>>> {
        self.inner.get_secret(account_key)
    }

    fn delete_secret(&self, account_key: &str) -> StoreResult<()> {
        self.inner.delete_secret(account_key)
    }
}

#[test]
fn chunked_credential_vault_handles_small_and_large_oauth_secrets_within_windows_limit() {
    const WINDOWS_CRED_MAX_BLOB: usize = 2_560;
    let vault = ChunkedCredentialVault::new(CappedMemoryVault::new(WINDOWS_CRED_MAX_BLOB));
    let account_id = AccountId::new_v7();
    let key = microsoft_oauth_key(account_id);

    // Small secret (500 bytes) is stored directly without chunk entries.
    let small = vec![b'a'; 500];
    vault
        .set_secret(&key, &small)
        .expect("store 500-byte secret");
    assert_eq!(
        vault.get_secret(&key).expect("read small").as_deref(),
        Some(&small)
    );
    assert_eq!(
        vault
            .inner()
            .get_secret(&format!("{key}#chunk:0"))
            .expect("probe"),
        None
    );

    // Large Microsoft Graph OAuth payload (4,500 bytes) chunks cleanly under 2,560-byte cap.
    let large: Vec<u8> = (0..4_500).map(|i| b'A' + (i % 26) as u8).collect();
    vault
        .set_secret(&key, &large)
        .expect("store 4,500-byte oauth payload");
    assert_eq!(
        vault.get_secret(&key).expect("read large").as_deref(),
        Some(&large)
    );
    assert!(
        vault
            .inner()
            .get_secret(&format!("{key}#chunk:2"))
            .expect("chunk 2")
            .is_some()
    );

    // Overwriting a large secret with a small one deletes all stale chunks.
    vault
        .set_secret(&key, &small)
        .expect("overwrite large with small");
    assert_eq!(
        vault
            .get_secret(&key)
            .expect("read small after overwrite")
            .as_deref(),
        Some(&small)
    );
    for idx in 0..3 {
        assert_eq!(
            vault
                .inner()
                .get_secret(&format!("{key}#chunk:{idx}"))
                .expect("stale chunk probe"),
            None,
            "stale chunk {idx} must be deleted"
        );
    }

    // Overwriting a 4-chunk secret with a 2-chunk secret deletes trailing stale chunks.
    let extra_large = vec![b'x'; 6_500];
    let medium = vec![b'y'; 2_500];
    vault
        .set_secret(&key, &extra_large)
        .expect("store 4 chunks");
    vault.set_secret(&key, &medium).expect("shrink to 2 chunks");
    assert_eq!(
        vault.get_secret(&key).expect("read medium").as_deref(),
        Some(&medium)
    );
    assert_eq!(
        vault
            .inner()
            .get_secret(&format!("{key}#chunk:2"))
            .expect("chunk 2 gone"),
        None
    );
    assert_eq!(
        vault
            .inner()
            .get_secret(&format!("{key}#chunk:3"))
            .expect("chunk 3 gone"),
        None
    );

    // Deleting removes both the sentinel and all chunks.
    vault.delete_secret(&key).expect("delete chunked");
    assert_eq!(vault.get_secret(&key).expect("deleted"), None);
    for idx in 0..4 {
        assert_eq!(
            vault
                .inner()
                .get_secret(&format!("{key}#chunk:{idx}"))
                .expect("chunk gone after delete"),
            None
        );
    }
}

#[test]
fn chunked_credential_vault_detects_tampering_missing_chunks_and_literal_prefix() {
    let vault = ChunkedCredentialVault::new(CappedMemoryVault::new(2_560));
    let key = "imap:integrity-test";

    let sentinel_like = b"__pigeon_chunked_v1__:1:literal-password".to_vec();
    vault
        .set_secret(key, &sentinel_like)
        .expect("store literal sentinel-like secret");
    assert_eq!(
        vault
            .get_secret(key)
            .expect("read sentinel-like")
            .as_deref(),
        Some(&sentinel_like)
    );

    let payload = vec![b'z'; 4_500];
    vault.set_secret(key, &payload).expect("store payload");
    vault
        .inner()
        .set_secret(&format!("{key}#chunk:1"), &vec![b'q'; 2_000])
        .expect("tamper chunk 1");
    let err = vault.get_secret(key).expect_err("tampered chunk must fail");
    assert!(err.to_string().contains("checksum"), "{err}");

    vault
        .inner()
        .delete_secret(&format!("{key}#chunk:1"))
        .expect("delete chunk 1");
    let err = vault.get_secret(key).expect_err("missing chunk must fail");
    assert!(
        err.to_string().contains("missing credential chunk"),
        "{err}"
    );

    let too_large = vec![0u8; MAX_CHUNKED_SECRET_BYTES + 1];
    assert!(vault.set_secret(key, &too_large).is_err());
}

#[cfg(unix)]
#[test]
fn unix_store_and_blob_files_enforce_owner_only_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().expect("tempdir");
    let data_dir = root.path().join("pigeon-data");
    std::fs::create_dir_all(&data_dir).expect("create data dir");
    std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o755))
        .expect("seed world-readable dir");

    let db_path = data_dir.join("pim.sqlite3");
    let blobs_dir = data_dir.join("blobs");
    let store = PimStore::open(
        StoreConfig::new(&db_path, &blobs_dir),
        Arc::new(MemoryCredentialVault::new()),
    )
    .expect("open store");

    let dir_mode = std::fs::metadata(&data_dir)
        .expect("data dir meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "data dir must be tightened to 0700");

    let blobs_mode = std::fs::metadata(&blobs_dir)
        .expect("blobs dir meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(blobs_mode, 0o700, "blobs root must be 0700");

    let db_mode = std::fs::metadata(&db_path)
        .expect("db meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(db_mode, 0o600, "pim.sqlite3 must be 0600");

    let stored = store
        .blobs()
        .write_raw_eml(AccountId::new_v7(), b"Subject: private\r\n\r\nhello")
        .expect("write blob");
    let blob_path = store
        .blobs()
        .resolve_path(&stored.relpath)
        .expect("resolve");
    let blob_mode = std::fs::metadata(&blob_path)
        .expect("blob meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(blob_mode, 0o600, "blob files must be 0600");

    for suffix in ["-wal", "-shm"] {
        let sidecar = data_dir.join(format!("pim.sqlite3{suffix}"));
        if sidecar.exists() {
            let mode = std::fs::metadata(&sidecar)
                .expect("sidecar meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "{suffix} must be 0600");
        }
    }
}

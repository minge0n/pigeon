use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pigeon_core::email_ast::{EmailAst, EmailBlock, InlineSpan, InlineStyle};
use pigeon_core::model::{AccountId, MessageId};
use pigeon_store::blobs::{BlobStore, RenderedHtmlKind};
use pigeon_store::keychain::{
    ChunkedCredentialVault, CredentialVault, KeyringCredentialVault, MAX_CHUNKED_SECRET_BYTES,
    MacOsKeychainVault, MemoryCredentialVault, caldav_oauth_key, caldav_password_key,
    imap_password_key, microsoft_oauth_key,
};
use pigeon_store::{StoreError, StoreResult};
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

#[test]
fn attachment_storage_contains_windows_hostile_filenames_inside_blob_root() {
    let dir = tempdir().expect("tempdir");
    let blobs = BlobStore::new(dir.path().join("blobs")).expect("create blob store");
    let account_id = AccountId::new_v7();

    for hostile_relpath in ["", ".", "..", r"\\server\share\x.dll"] {
        assert!(
            blobs.resolve_path(hostile_relpath).is_err(),
            "resolve_path must reject {hostile_relpath:?}"
        );
    }
    #[cfg(windows)]
    for windows_hostile_relpath in [
        "C:version.dll",
        "acct/attachments/ab/hash/C:version.dll",
        "acct/attachments/ab/hash/file.txt:ads",
    ] {
        assert!(
            blobs.resolve_path(windows_hostile_relpath).is_err(),
            "resolve_path must reject {windows_hostile_relpath:?} on Windows"
        );
    }

    let nfd_korean = "\u{1112}\u{116C}\u{110B}\u{1174}\u{1105}\u{1169}\u{11A8}.pdf";
    let attachment_cases = [
        ("C:evil.pdf", "C_evil.pdf"),
        ("C:version.dll", "C_version.dll"),
        ("Re: 10:30 notes.pdf", "Re_ 10_30 notes.pdf"),
        (r"\\server\share\x.dll", "x.dll"),
        ("file.txt:ads", "file.txt_ads"),
        ("What now?.pdf", "What now_.pdf"),
        ("a|b.pdf", "a_b.pdf"),
        ("say \"hi\".pdf", "say _hi_.pdf"),
        ("star*.csv", "star_.csv"),
        ("CON.txt", "_CON.txt"),
        ("nul.pdf", "_nul.pdf"),
        ("com1", "_com1"),
        ("trailing. .", "trailing"),
        (nfd_korean, "회의록.pdf"),
    ];

    for (index, (raw_name, expected_name)) in attachment_cases.iter().enumerate() {
        let payload = format!("payload-{index}-{raw_name}").into_bytes();
        let stored = blobs
            .write_attachment(account_id, raw_name, &payload)
            .unwrap_or_else(|err| panic!("write_attachment failed for {raw_name:?}: {err}"));
        assert!(
            stored.relpath.ends_with(&format!("/{expected_name}")),
            "expected relpath ending with /{expected_name}, got {}",
            stored.relpath
        );
        let resolved = blobs
            .resolve_path(&stored.relpath)
            .expect("resolve stored attachment");
        assert!(
            resolved.starts_with(blobs.root()),
            "resolved path {} must stay inside {}",
            resolved.display(),
            blobs.root().display()
        );
        assert_eq!(
            blobs
                .read_attachment(&stored.relpath, Some(&stored.sha256_hex))
                .expect("read back stored attachment"),
            payload
        );
    }
}

#[test]
fn write_attachment_caps_overlong_filenames_preserving_extension_and_utf8_boundaries() {
    let temp = tempfile::tempdir().expect("tempdir");
    let blobs = BlobStore::new(temp.path().join("blobs")).expect("blob store");
    let account_id = AccountId::new_v7();

    let long_double_ext = format!("{}.exe.pdf", "a".repeat(260));
    let long_hangul = format!("{}.pdf", "가".repeat(120));
    let reserved_after_cut = format!("CON{}a.txt", " ".repeat(200));
    let long_reserved_prefix = format!("CON.{}.pdf", "a".repeat(250));
    let long_overlong_ext = format!("{}.exe.{}", "a".repeat(196), "b".repeat(60));

    for (idx, raw_name) in [
        &long_double_ext,
        &long_hangul,
        &reserved_after_cut,
        &long_reserved_prefix,
        &long_overlong_ext,
    ]
    .into_iter()
    .enumerate()
    {
        let payload = format!("overlong-payload-{idx}").into_bytes();
        let stored = blobs
            .write_attachment(account_id, raw_name, &payload)
            .unwrap_or_else(|err| panic!("write_attachment failed for case {idx}: {err}"));
        let stored_name = stored.relpath.rsplit('/').next().expect("filename segment");
        assert!(
            stored_name.len() <= 200,
            "stored filename must be <= 200 bytes, got {} bytes: {stored_name}",
            stored_name.len()
        );
        assert_eq!(
            pigeon_core::model::normalize_filename_nfc(stored_name),
            stored_name,
            "capped filename must remain NFC-normalized and idempotent"
        );
        assert_eq!(
            blobs
                .read_attachment(&stored.relpath, Some(&stored.sha256_hex))
                .expect("read back overlong attachment"),
            payload
        );
        blobs
            .delete_blob(&stored.relpath)
            .expect("delete overlong attachment");
        assert!(
            !blobs
                .resolve_path(&stored.relpath)
                .expect("resolve deleted path")
                .exists()
        );
    }

    let double_ext_stored = blobs
        .write_attachment(account_id, &long_double_ext, b"pdf-bytes")
        .expect("write double ext");
    let double_ext_name = double_ext_stored.relpath.rsplit('/').next().unwrap();
    assert!(
        double_ext_name.ends_with(".pdf")
            && !double_ext_name.ends_with(".exe")
            && !double_ext_name.ends_with(".exe."),
        "expected preserved .pdf extension, got {double_ext_name}"
    );

    let reserved_stored = blobs
        .write_attachment(account_id, &reserved_after_cut, b"txt-bytes")
        .expect("write reserved after cut");
    assert!(
        reserved_stored.relpath.ends_with("/_CON.txt"),
        "expected _CON.txt, got {}",
        reserved_stored.relpath
    );

    let reserved_prefix_stored = blobs
        .write_attachment(account_id, &long_reserved_prefix, b"pdf-bytes-2")
        .expect("write reserved prefix");
    let reserved_prefix_name = reserved_prefix_stored.relpath.rsplit('/').next().unwrap();
    assert!(
        reserved_prefix_name.starts_with("_CON.")
            && reserved_prefix_name.ends_with(".pdf")
            && reserved_prefix_name.len() <= 200,
        "expected _CON.*.pdf <= 200 bytes, got {reserved_prefix_name}"
    );

    let overlong_ext_stored = blobs
        .write_attachment(account_id, &long_overlong_ext, b"bin-bytes")
        .expect("write overlong ext");
    let overlong_ext_name = overlong_ext_stored.relpath.rsplit('/').next().unwrap();
    assert!(
        !overlong_ext_name.ends_with(".exe"),
        "must not expose .exe extension when capping overlong extension: {overlong_ext_name}"
    );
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
            .get_secret(&format!("{key}#g0#chunk:0"))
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
            .get_secret(&format!("{key}#g0#chunk:2"))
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
    for generation in [0u8, 1u8] {
        for idx in 0..3 {
            assert_eq!(
                vault
                    .inner()
                    .get_secret(&format!("{key}#g{generation}#chunk:{idx}"))
                    .expect("stale chunk probe"),
                None,
                "stale chunk g{generation}#{idx} must be deleted"
            );
        }
    }

    // Overwriting a 4-chunk secret with a 2-chunk secret rotates generation and deletes old chunks.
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
    for idx in 0..4 {
        assert_eq!(
            vault
                .inner()
                .get_secret(&format!("{key}#g0#chunk:{idx}"))
                .expect("old generation chunk gone"),
            None
        );
    }
    assert!(
        vault
            .inner()
            .get_secret(&format!("{key}#g1#chunk:1"))
            .expect("active generation chunk 1 present")
            .is_some()
    );
    assert_eq!(
        vault
            .inner()
            .get_secret(&format!("{key}#g1#chunk:2"))
            .expect("chunk 2 gone"),
        None
    );

    // Deleting removes both the sentinel and all chunks across generations.
    vault.delete_secret(&key).expect("delete chunked");
    assert_eq!(vault.get_secret(&key).expect("deleted"), None);
    for generation in [0u8, 1u8] {
        for idx in 0..4 {
            assert_eq!(
                vault
                    .inner()
                    .get_secret(&format!("{key}#g{generation}#chunk:{idx}"))
                    .expect("chunk gone after delete"),
                None
            );
        }
    }
}

#[test]
fn chunked_credential_vault_detects_tampering_missing_chunks_and_literal_prefix() {
    let vault = ChunkedCredentialVault::new(CappedMemoryVault::new(2_560));
    let key = "imap:integrity-test";

    for literal in [
        b"__pigeon_chunked_v1__:1:literal-password".to_vec(),
        b"__pigeon_chunked_v2__:0:1:literal-password".to_vec(),
    ] {
        vault
            .set_secret(key, &literal)
            .expect("store literal sentinel-like secret");
        assert_eq!(
            vault
                .get_secret(key)
                .expect("read sentinel-like")
                .as_deref(),
            Some(&literal)
        );
    }

    vault.delete_secret(key).expect("reset key");
    let payload = vec![b'z'; 4_500];
    vault.set_secret(key, &payload).expect("store payload");
    vault
        .inner()
        .set_secret(&format!("{key}#g0#chunk:1"), &vec![b'q'; 2_000])
        .expect("tamper chunk 1");
    let err = vault.get_secret(key).expect_err("tampered chunk must fail");
    assert!(err.to_string().contains("checksum"), "{err}");

    vault
        .inner()
        .delete_secret(&format!("{key}#g0#chunk:1"))
        .expect("delete chunk 1");
    let err = vault.get_secret(key).expect_err("missing chunk must fail");
    assert!(
        err.to_string().contains("missing credential chunk"),
        "{err}"
    );

    let too_large = vec![0u8; MAX_CHUNKED_SECRET_BYTES + 1];
    assert!(vault.set_secret(key, &too_large).is_err());
}

#[derive(Debug)]
struct FaultInjectingVault {
    inner: MemoryCredentialVault,
    fail_on_key: Mutex<Option<String>>,
    fail_get_on_key: Mutex<Option<String>>,
    fail_delete_on_key: Mutex<Option<String>>,
}

impl FaultInjectingVault {
    fn new() -> Self {
        Self {
            inner: MemoryCredentialVault::new(),
            fail_on_key: Mutex::new(None),
            fail_get_on_key: Mutex::new(None),
            fail_delete_on_key: Mutex::new(None),
        }
    }

    fn set_fail_on_key(&self, key: Option<String>) {
        *self.fail_on_key.lock().expect("lock") = key;
    }

    fn set_fail_get_on_key(&self, key: Option<String>) {
        *self.fail_get_on_key.lock().expect("lock") = key;
    }

    fn set_fail_delete_on_key(&self, key: Option<String>) {
        *self.fail_delete_on_key.lock().expect("lock") = key;
    }
}

impl CredentialVault for FaultInjectingVault {
    fn set_secret(&self, account_key: &str, secret: &[u8]) -> StoreResult<()> {
        if self.fail_on_key.lock().expect("lock").as_deref() == Some(account_key) {
            return Err(StoreError::Keychain(format!(
                "simulated write failure on {account_key}"
            )));
        }
        self.inner.set_secret(account_key, secret)
    }

    fn get_secret(&self, account_key: &str) -> StoreResult<Option<Zeroizing<Vec<u8>>>> {
        if self.fail_get_on_key.lock().expect("lock").as_deref() == Some(account_key) {
            return Err(StoreError::Keychain(format!(
                "simulated read failure on {account_key}"
            )));
        }
        self.inner.get_secret(account_key)
    }

    fn delete_secret(&self, account_key: &str) -> StoreResult<()> {
        if self.fail_delete_on_key.lock().expect("lock").as_deref() == Some(account_key) {
            return Err(StoreError::Keychain(format!(
                "simulated delete failure on {account_key}"
            )));
        }
        self.inner.delete_secret(account_key)
    }
}

#[test]
fn chunked_credential_vault_preserves_prior_secret_on_mid_rotation_failure() {
    let vault = ChunkedCredentialVault::new(FaultInjectingVault::new());
    let key = "acc:microsoft-oauth";
    let initial: Vec<u8> = (0..5_000).map(|i| b'A' + (i % 26) as u8).collect();
    let replacement: Vec<u8> = (0..6_500).map(|i| b'a' + (i % 26) as u8).collect();

    vault.set_secret(key, &initial).expect("store initial");
    vault
        .inner()
        .set_fail_on_key(Some(format!("{key}#g1#chunk:2")));
    let err = vault
        .set_secret(key, &replacement)
        .expect_err("mid-rotation failure must return error");
    assert!(err.to_string().contains("simulated write failure"), "{err}");

    assert_eq!(
        vault
            .get_secret(key)
            .expect("prior secret must remain readable")
            .as_deref(),
        Some(&initial)
    );
    for idx in 0..4 {
        assert_eq!(
            vault
                .inner()
                .get_secret(&format!("{key}#g1#chunk:{idx}"))
                .expect("probe rolled-back chunk"),
            None,
            "partial next-generation chunk {idx} must be cleaned up"
        );
    }

    vault.inner().set_fail_on_key(Some(key.to_string()));
    let err = vault
        .set_secret(key, &replacement)
        .expect_err("header commit failure must return error");
    assert!(err.to_string().contains("simulated write failure"), "{err}");
    assert_eq!(
        vault
            .get_secret(key)
            .expect("prior secret must survive header commit failure")
            .as_deref(),
        Some(&initial)
    );
    for idx in 0..4 {
        assert_eq!(
            vault
                .inner()
                .get_secret(&format!("{key}#g1#chunk:{idx}"))
                .expect("probe rolled-back chunk after header failure"),
            None
        );
    }
}

#[test]
fn chunked_credential_vault_propagates_header_read_error_and_cleans_both_generations_on_delete() {
    let vault = ChunkedCredentialVault::new(FaultInjectingVault::new());
    let key = "acc:read-fault-and-delete";
    let initial: Vec<u8> = (0..5_000).map(|i| b'A' + (i % 26) as u8).collect();
    let replacement: Vec<u8> = (0..4_500).map(|i| b'a' + (i % 26) as u8).collect();

    vault
        .set_secret(key, &initial)
        .expect("store initial in g0");
    vault.inner().set_fail_get_on_key(Some(key.to_string()));
    let err = vault
        .set_secret(key, &replacement)
        .expect_err("header read failure must propagate instead of overwriting g0");
    assert!(err.to_string().contains("simulated read failure"), "{err}");

    vault.inner().set_fail_get_on_key(None);
    assert_eq!(
        vault
            .get_secret(key)
            .expect("initial secret must stay intact")
            .as_deref(),
        Some(&initial)
    );

    vault
        .set_secret(key, &replacement)
        .expect("rotate active chunks to g1");
    vault
        .inner()
        .set_secret(&format!("{key}#g0#chunk:0"), b"stale-0")
        .expect("seed stale g0 chunk 0");
    vault
        .inner()
        .set_secret(&format!("{key}#g0#chunk:1"), b"stale-1")
        .expect("seed stale g0 chunk 1");
    vault
        .inner()
        .set_secret(&format!("{key}#g0#chunk:2"), b"stale-2")
        .expect("seed stale g0 chunk 2");
    vault
        .inner()
        .set_secret(&format!("{key}#g0#chunk:3"), b"stale-3")
        .expect("seed stale g0 chunk 3");

    vault
        .delete_secret(key)
        .expect("delete must sweep both g0 and g1");
    assert_eq!(vault.get_secret(key).expect("deleted"), None);
    for generation in [0u8, 1u8] {
        for idx in 0..4 {
            assert_eq!(
                vault
                    .inner()
                    .get_secret(&format!("{key}#g{generation}#chunk:{idx}"))
                    .expect("probe deleted chunk"),
                None,
                "stale chunk g{generation}#{idx} must be deleted"
            );
        }
    }
}

#[test]
fn chunked_credential_vault_reads_and_upgrades_legacy_v1_entries() {
    let vault = ChunkedCredentialVault::new(MemoryCredentialVault::new());
    let key = "acc:legacy-oauth";
    let legacy_secret: Vec<u8> = (0..4_500).map(|i| b'0' + (i % 10) as u8).collect();

    // Hand-seeded v1 header with SHA-256 of 4500 repeating ASCII digits "0123456789" * 450.
    let expected_chunks: Vec<&[u8]> = legacy_secret.chunks(2_000).collect();
    assert_eq!(expected_chunks.len(), 3);
    for (idx, chunk) in expected_chunks.iter().enumerate() {
        vault
            .inner()
            .set_secret(&format!("{key}#chunk:{idx}"), chunk)
            .expect("seed legacy chunk");
    }
    let blobs_dir = tempdir().expect("tempdir");
    let blobs = BlobStore::new(blobs_dir.path().join("blobs")).expect("blobs");
    let hash = blobs
        .write_attachment(AccountId::new_v7(), "hash.bin", &legacy_secret)
        .expect("compute independent sha256")
        .sha256_hex;
    vault
        .inner()
        .set_secret(key, format!("__pigeon_chunked_v1__:3:{hash}").as_bytes())
        .expect("seed legacy header");

    assert_eq!(
        vault
            .get_secret(key)
            .expect("read legacy v1 secret")
            .as_deref(),
        Some(&legacy_secret)
    );

    let rotated: Vec<u8> = (0..4_200).map(|i| b'K' + (i % 12) as u8).collect();
    vault.set_secret(key, &rotated).expect("upgrade to v2");
    assert_eq!(
        vault.get_secret(key).expect("read upgraded").as_deref(),
        Some(&rotated)
    );
    for idx in 0..3 {
        assert_eq!(
            vault
                .inner()
                .get_secret(&format!("{key}#chunk:{idx}"))
                .expect("legacy chunk cleaned"),
            None,
            "legacy chunk {idx} must be deleted on upgrade"
        );
    }
}

#[test]
fn chunked_credential_vault_concurrent_reads_and_rotations_never_observe_torn_state() {
    let vault = Arc::new(ChunkedCredentialVault::new(MemoryCredentialVault::new()));
    let key = "acc:concurrent-oauth";
    let secret_a: Vec<u8> = (0..5_100).map(|i| b'A' + (i % 26) as u8).collect();
    let secret_b: Vec<u8> = (0..6_300).map(|i| b'a' + (i % 26) as u8).collect();
    vault.set_secret(key, &secret_a).expect("seed secret_a");

    let done = Arc::new(AtomicBool::new(false));
    let reads_completed = Arc::new(AtomicUsize::new(0));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let vault = Arc::clone(&vault);
        let done = Arc::clone(&done);
        let reads_completed = Arc::clone(&reads_completed);
        let expected_a = secret_a.clone();
        let expected_b = secret_b.clone();
        readers.push(std::thread::spawn(move || {
            while !done.load(Ordering::Acquire) || reads_completed.load(Ordering::Relaxed) < 6_000 {
                let value = vault
                    .get_secret(key)
                    .expect("concurrent read must never return checksum or missing-chunk error")
                    .expect("secret must remain present");
                assert!(
                    value.as_slice() == expected_a.as_slice()
                        || value.as_slice() == expected_b.as_slice(),
                    "reader observed torn secret of {} bytes",
                    value.len()
                );
                reads_completed.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    for iteration in 0..200 {
        let next = if iteration % 2 == 0 {
            &secret_b
        } else {
            &secret_a
        };
        vault.set_secret(key, next).expect("rotate secret");
    }
    done.store(true, Ordering::Release);

    for handle in readers {
        handle.join().expect("reader thread clean");
    }
    assert!(reads_completed.load(Ordering::Relaxed) >= 6_000);
}

#[cfg(unix)]
#[test]
fn unix_store_and_blob_files_enforce_owner_only_permissions() {
    use std::os::unix::fs::PermissionsExt;

    use pigeon_store::{PimStore, StoreConfig};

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

#[test]
fn chunked_credential_vault_delete_retry_after_mid_chunk_failure_leaves_no_orphans() {
    let vault = ChunkedCredentialVault::new(FaultInjectingVault::new());
    let key = "acc:delete-retry-oauth";
    let payload: Vec<u8> = (0..6_500).map(|i| b'M' + (i % 10) as u8).collect();

    vault
        .set_secret(key, &payload)
        .expect("store 4-chunk secret");
    vault
        .inner()
        .set_fail_delete_on_key(Some(format!("{key}#g0#chunk:1")));

    let err = vault
        .delete_secret(key)
        .expect_err("mid-chunk delete failure must propagate");
    assert!(
        err.to_string().contains("simulated delete failure"),
        "{err}"
    );
    assert!(
        vault
            .inner()
            .get_secret(key)
            .expect("probe header")
            .is_some(),
        "header must remain until chunks are deleted so retry knows chunk count"
    );

    vault.inner().set_fail_delete_on_key(None);
    vault
        .delete_secret(key)
        .expect("retry delete must remove remaining chunks and header");

    assert_eq!(vault.get_secret(key).expect("deleted"), None);
    assert_eq!(vault.inner().get_secret(key).expect("header gone"), None);
    for idx in 0..4 {
        assert_eq!(
            vault
                .inner()
                .get_secret(&format!("{key}#g0#chunk:{idx}"))
                .expect("probe chunk"),
            None,
            "chunk {idx} must not be orphaned after delete retry"
        );
    }
}

#[test]
fn legacy_colon_attachments_read_and_purge_and_batch_delete_continues_on_error() {
    use chrono::{Duration, TimeZone, Utc};
    use pigeon_core::model::{
        Account, AccountSettings, AttachmentId, AttachmentMeta, BodyCacheState,
        CalendarCapabilities, Collection, CollectionId, CollectionKind, Message,
        ProviderCapabilities, ProviderKind, SystemRole, ThreadId,
    };
    use pigeon_store::writer::{IngestMessage, MailSyncBatch, PimStore, StoreConfig};

    let dir = tempdir().expect("tempdir");
    let store = PimStore::open(
        StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
        Arc::new(MemoryCredentialVault::new()),
    )
    .expect("open store");
    let account_id = AccountId::new_v7();
    let ts = Utc.timestamp_millis_opt(1_700_000_000_000).unwrap();
    store
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: "user@example.com".into(),
            display_name: "Test".into(),
            accent_color_hex: 0,
            mail_sync_cursor: Default::default(),
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: ts,
        })
        .expect("upsert account");
    let inbox = CollectionId::new_v7();
    store
        .upsert_collection(&Collection {
            id: inbox,
            account_id,
            remote_id: "INBOX".into(),
            display_name: "Inbox".into(),
            kind: CollectionKind::ImapFolder,
            system_role: Some(SystemRole::Inbox),
            unread_threads: 0,
            total_threads: 0,
            imap_uid_validity: None,
            imap_uid_next: None,
            imap_highest_modseq: None,
            imap_min_synced_uid: None,
            path: Default::default(),
        })
        .expect("upsert inbox");

    let make_ingest = |uid: u32, raw_rel: String, att_name: &str, att_rel: String| {
        let (mid, tid) = (MessageId::new_v7(), ThreadId::new_v7());
        IngestMessage {
            message: Message {
                id: mid,
                thread_id: tid,
                account_id,
                remote_id: format!("r-{uid}"),
                rfc_message_id: Some(format!("<r-{uid}@example.com>")),
                header_fingerprint: format!("fp-{uid}"),
                orphaned_at: None,
                in_reply_to: None,
                references: vec![],
                from: vec![],
                to: vec![],
                cc: vec![],
                bcc: vec![],
                reply_to: vec![],
                subject: format!("s-{uid}"),
                novel_snippet: "n".into(),
                plain_search_text: "n".into(),
                sent_at: ts,
                received_at: ts,
                is_unread: false,
                is_starred: false,
                is_draft: false,
                is_optimistic_send: false,
                body_cache_state: BodyCacheState::BodyCached,
                sanitized_html_relpath: None,
                quoted_html_relpath: None,
                raw_eml_relpath: Some(raw_rel),
            },
            remote_thread_id: None,
            collection_ids: vec![(inbox, Some(uid))],
            attachments: vec![AttachmentMeta {
                id: AttachmentId::new_v7(),
                message_id: mid,
                thread_id: tid,
                remote_part_id: "2".into(),
                filename: att_name.into(),
                mime_type: "application/pdf".into(),
                byte_size: 4,
                content_id: None,
                is_inline: false,
                is_calendar_invite: false,
                sha256_hex: None,
                local_cache_relpath: Some(att_rel),
            }],
            invite_links: vec![],
        }
    };

    #[cfg(not(windows))]
    {
        let mut msgs = Vec::new();
        let mut disk_relpaths = Vec::new();
        for uid in 1..=3u32 {
            let raw_rel = store
                .blobs()
                .write_raw_eml(
                    account_id,
                    format!("Subject: legacy {uid}\r\n\r\nx").as_bytes(),
                )
                .expect("write raw eml")
                .relpath;
            let body = format!("legacy-att-{uid}").into_bytes();
            let stored = store
                .blobs()
                .write_attachment(account_id, "plain.pdf", &body)
                .expect("write seed attachment");
            let legacy_rel = stored.relpath.replace("plain.pdf", "Re: 10:30 notes.pdf");
            std::fs::rename(
                store.blobs().root().join(&stored.relpath),
                store.blobs().root().join(&legacy_rel),
            )
            .expect("rename to legacy 0.2.x colon path");

            assert_eq!(
                store
                    .blobs()
                    .read_attachment(&legacy_rel, None)
                    .expect("legacy 0.2.x colon attachment must remain readable"),
                body
            );

            msgs.push(make_ingest(
                uid,
                raw_rel.clone(),
                "Re: 10:30 notes.pdf",
                legacy_rel.clone(),
            ));
            disk_relpaths.push(raw_rel);
            disk_relpaths.push(legacy_rel);
        }

        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    upserted_messages: msgs,
                    ..Default::default()
                },
            )
            .expect("ingest legacy messages");
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    vanished_copies: vec![(inbox, 1), (inbox, 2), (inbox, 3)],
                    ..Default::default()
                },
            )
            .expect("soft-orphan legacy messages");

        let purged = store
            .purge_expired_soft_orphans(Utc::now() + Duration::days(8))
            .expect("purge expired legacy messages");
        assert_eq!(purged, 3);
        let root = store.blobs().root();
        let remaining: Vec<_> = disk_relpaths
            .iter()
            .filter(|rel| root.join(rel).exists())
            .collect();
        assert!(
            remaining.is_empty(),
            "all legacy colon attachments and raw emls must be deleted, left: {remaining:?}"
        );
    }

    let mut partial_msgs = Vec::new();
    let mut valid_disk_relpaths = Vec::new();
    for uid in 10..=12u32 {
        let raw_rel = store
            .blobs()
            .write_raw_eml(
                account_id,
                format!("Subject: batch {uid}\r\n\r\nx").as_bytes(),
            )
            .expect("write raw eml")
            .relpath;
        valid_disk_relpaths.push(raw_rel.clone());
        let att_rel = if uid == 10 {
            "../invalid/escape.pdf".to_string()
        } else {
            let stored = store
                .blobs()
                .write_attachment(account_id, "report.pdf", format!("att-{uid}").as_bytes())
                .expect("write valid attachment");
            valid_disk_relpaths.push(stored.relpath.clone());
            stored.relpath
        };
        partial_msgs.push(make_ingest(uid, raw_rel, "report.pdf", att_rel));
    }

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: partial_msgs,
                ..Default::default()
            },
        )
        .expect("ingest batch messages");
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                vanished_copies: vec![(inbox, 10), (inbox, 11), (inbox, 12)],
                ..Default::default()
            },
        )
        .expect("soft-orphan batch messages");

    let err = store
        .purge_expired_soft_orphans(Utc::now() + Duration::days(8))
        .expect_err("invalid attachment path must still surface an error");
    assert!(
        matches!(err, StoreError::InvalidBlobPath(_)),
        "expected InvalidBlobPath, got {err:?}"
    );
    let root = store.blobs().root();
    let remaining: Vec<_> = valid_disk_relpaths
        .iter()
        .filter(|rel| root.join(rel).exists())
        .collect();
    assert!(
        remaining.is_empty(),
        "batch file deletion must continue past errors and delete remaining valid files, left: {remaining:?}"
    );
}

#[test]
fn record_attachment_file_cleans_up_unreferenced_previous_blob() {
    use chrono::{TimeZone, Utc};
    use pigeon_core::model::{
        Account, AccountSettings, AttachmentId, AttachmentMeta, BodyCacheState,
        CalendarCapabilities, Collection, CollectionId, CollectionKind, Message,
        ProviderCapabilities, ProviderKind, SystemRole, ThreadId,
    };
    use pigeon_store::writer::{IngestMessage, MailSyncBatch, PimStore, StoreConfig};

    let dir = tempdir().expect("tempdir");
    let store = PimStore::open(
        StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
        Arc::new(MemoryCredentialVault::new()),
    )
    .expect("open store");

    let account_id = AccountId::new_v7();
    let ts = Utc.timestamp_millis_opt(1_700_000_000_000).unwrap();
    store
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: "cleanup@example.com".to_string(),
            display_name: "Cleanup".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: Default::default(),
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: ts,
        })
        .expect("upsert account");

    let inbox = CollectionId::new_v7();
    store
        .upsert_collection(&Collection {
            id: inbox,
            account_id,
            remote_id: "INBOX".to_string(),
            display_name: "Inbox".to_string(),
            kind: CollectionKind::ImapFolder,
            system_role: Some(SystemRole::Inbox),
            unread_threads: 0,
            total_threads: 0,
            imap_uid_validity: None,
            imap_uid_next: None,
            imap_highest_modseq: None,
            imap_min_synced_uid: None,
            path: Default::default(),
        })
        .expect("upsert inbox");

    let old_blob = store
        .blobs()
        .write_attachment(account_id, "old-name.pdf", b"same-content")
        .expect("write old blob");
    let new_blob = store
        .blobs()
        .write_attachment(account_id, "new-name.pdf", b"same-content")
        .expect("write new blob");
    let shared_blob = store
        .blobs()
        .write_attachment(account_id, "shared.pdf", b"shared-content")
        .expect("write shared blob");

    let att_solo_id = AttachmentId::new_v7();
    let att_shared_a_id = AttachmentId::new_v7();
    let att_shared_b_id = AttachmentId::new_v7();
    let make_msg = |uid: u32, att_id: AttachmentId, filename: &str, relpath: String| {
        let (msg_id, thread_id) = (MessageId::new_v7(), ThreadId::new_v7());
        IngestMessage {
            message: Message {
                id: msg_id,
                thread_id,
                account_id,
                remote_id: format!("r-{uid}"),
                rfc_message_id: Some(format!("<cleanup-{uid}@example.com>")),
                header_fingerprint: format!("fp-{uid}"),
                orphaned_at: None,
                in_reply_to: None,
                references: Vec::new(),
                from: Vec::new(),
                to: Vec::new(),
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: Vec::new(),
                subject: format!("Msg {uid}"),
                novel_snippet: "s".to_string(),
                plain_search_text: "body".to_string(),
                sent_at: ts,
                received_at: ts,
                is_unread: false,
                is_starred: false,
                is_draft: false,
                is_optimistic_send: false,
                body_cache_state: BodyCacheState::BodyCached,
                sanitized_html_relpath: None,
                quoted_html_relpath: None,
                raw_eml_relpath: None,
            },
            remote_thread_id: None,
            collection_ids: vec![(inbox, Some(uid))],
            attachments: vec![AttachmentMeta {
                id: att_id,
                message_id: msg_id,
                thread_id,
                remote_part_id: "1".to_string(),
                filename: filename.to_string(),
                mime_type: "application/pdf".to_string(),
                byte_size: 12,
                content_id: None,
                is_inline: false,
                is_calendar_invite: false,
                sha256_hex: None,
                local_cache_relpath: Some(relpath),
            }],
            invite_links: Vec::new(),
        }
    };

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![
                    make_msg(1, att_solo_id, "old-name.pdf", old_blob.relpath.clone()),
                    make_msg(
                        2,
                        att_shared_a_id,
                        "shared.pdf",
                        shared_blob.relpath.clone(),
                    ),
                    make_msg(
                        3,
                        att_shared_b_id,
                        "shared.pdf",
                        shared_blob.relpath.clone(),
                    ),
                ],
                ..Default::default()
            },
        )
        .expect("ingest messages");

    let old_path = store
        .blobs()
        .resolve_path(&old_blob.relpath)
        .expect("resolve old");
    let new_path = store
        .blobs()
        .resolve_path(&new_blob.relpath)
        .expect("resolve new");
    let shared_path = store
        .blobs()
        .resolve_path(&shared_blob.relpath)
        .expect("resolve shared");
    assert!(old_path.exists());
    assert!(new_path.exists());
    assert!(shared_path.exists());

    store
        .record_attachment_file(att_solo_id, &new_blob.relpath)
        .expect("repoint solo attachment");
    assert!(
        !old_path.exists(),
        "unreferenced previous attachment blob must be removed"
    );
    assert!(new_path.exists(), "new attachment blob must remain");

    store
        .record_attachment_file(att_shared_a_id, &new_blob.relpath)
        .expect("repoint one shared attachment");
    assert!(
        shared_path.exists(),
        "shared blob still referenced by att_shared_b_id must remain"
    );
}

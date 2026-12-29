use std::fs;
#[cfg(not(target_os = "macos"))]
use std::path::PathBuf;
#[cfg(not(target_os = "macos"))]
use std::process::Command;

use pigeon_updater::{
    COMPILED_APP_VERSION, EmbeddedReleaseMetadata, ReleaseSigningKey, Sha256Digest, UpdateTarget,
    format_embedded_release_metadata, read_embedded_release_metadata, resolve_current_version,
    schema_signing_payload, signing_payload,
};
use semver::Version;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

#[cfg(not(target_os = "macos"))]
use pigeon_core::app_identity::TRUSTED_BUNDLE_IDS;
#[cfg(not(target_os = "macos"))]
use pigeon_updater::{
    AppBundle, InstallBlocker, UpdateChannel, UpdateCheck, UpdateError, Updater, UpdaterConfig,
};
#[cfg(not(target_os = "macos"))]
use serde_json::json;
#[cfg(not(target_os = "macos"))]
use wiremock::matchers::path;
#[cfg(not(target_os = "macos"))]
use wiremock::{Mock, MockServer, ResponseTemplate};

fn digest(bytes: &[u8]) -> Sha256Digest {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    Sha256Digest::finish(hasher)
}

#[test]
fn compiled_version_and_override_resolution_work_on_every_platform() {
    assert_eq!(
        resolve_current_version(None, None)
            .expect("default compiled version")
            .to_string(),
        COMPILED_APP_VERSION
    );
    assert_eq!(
        resolve_current_version(Some("0.3.0-alpha.7"), None)
            .expect("override")
            .to_string(),
        "0.3.0-alpha.7"
    );
}

#[test]
fn embedded_release_metadata_round_trips_across_chunk_boundaries() {
    let dir = TempDir::new().expect("dir");
    let bin = dir.path().join("pigeon-bin");
    let version = Version::parse("0.3.0-alpha.42").expect("version");

    // Place the record right across the 64 KiB read-chunk boundary.
    let mut bytes = vec![0x7f, b'E', b'L', b'F'];
    bytes.resize(65_530, 0x90);
    bytes.extend_from_slice(&format_embedded_release_metadata(&version, 5));
    bytes.extend_from_slice(b"trailing-data");
    fs::write(&bin, &bytes).expect("write binary");

    assert_eq!(
        read_embedded_release_metadata(&bin).expect("read metadata"),
        Some(EmbeddedReleaseMetadata {
            version,
            max_schema_version: 5,
        })
    );
}

#[test]
fn signing_payload_covers_every_platform_target_without_unknown_fallback() {
    let key = ReleaseSigningKey::generate().expect("key");
    let pubkey = key.public_key().expect("pubkey");
    let version = Version::parse("0.3.0").expect("version");
    let archive = b"portable-release-payload";
    let sha = digest(archive);

    for target in [
        UpdateTarget::MacosAarch64,
        UpdateTarget::MacosX8664,
        UpdateTarget::MacosUniversal,
        UpdateTarget::WindowsX8664,
        UpdateTarget::WindowsAarch64,
        UpdateTarget::LinuxX8664,
        UpdateTarget::LinuxAarch64,
    ] {
        let payload = signing_payload(&version, target, sha, archive.len() as u64);
        let sig = key.sign(&payload);
        pubkey.verify(&payload, &sig).expect("valid signature");

        let schema_payload = schema_signing_payload(&version, target, sha, archive.len() as u64, 5);
        let schema_sig = key.sign(&schema_payload);
        pubkey
            .verify(&schema_payload, &schema_sig)
            .expect("valid schema signature");
        let tampered_schema_payload =
            schema_signing_payload(&version, target, sha, archive.len() as u64, 6);
        assert!(
            pubkey
                .verify(&tampered_schema_payload, &schema_sig)
                .is_err(),
            "tampered max_schema_version must fail verification"
        );
    }

    assert_eq!(UpdateTarget::for_platform("linux", "riscv64"), None);
    assert_eq!(UpdateTarget::for_platform("solaris", "x86_64"), None);
}

#[cfg(not(target_os = "macos"))]
fn portable_binary_bytes(version: &str, max_schema_version: i32) -> Vec<u8> {
    let mut bytes = if cfg!(windows) {
        b"MZ\x90\x00portable-pe-payload".to_vec()
    } else {
        b"\x7fELF\x02\x01portable-elf-payload".to_vec()
    };
    let parsed = Version::parse(version).expect("semver");
    bytes.extend_from_slice(&format_embedded_release_metadata(
        &parsed,
        max_schema_version,
    ));
    bytes
}

#[cfg(not(target_os = "macos"))]
fn installed_binary_name() -> &'static str {
    if cfg!(windows) {
        "pigeon.exe"
    } else {
        "pigeon"
    }
}

#[cfg(not(target_os = "macos"))]
#[test]
fn portable_containing_refuses_cargo_target_builds_and_accepts_installed_binary() {
    let dir = TempDir::new().expect("dir");
    let cargo_bin = dir
        .path()
        .join("repo/target/debug")
        .join(installed_binary_name());
    fs::create_dir_all(cargo_bin.parent().expect("parent")).expect("cargo dir");
    fs::write(cargo_bin.parent().expect("parent").join(".cargo-lock"), b"").expect("lock");
    fs::write(&cargo_bin, portable_binary_bytes("0.3.0", 5)).expect("write cargo bin");
    assert_eq!(
        AppBundle::containing(&cargo_bin),
        Err(InstallBlocker::NotBundled)
    );

    let installed = dir.path().join("install").join(installed_binary_name());
    fs::create_dir_all(installed.parent().expect("parent")).expect("install dir");
    fs::write(&installed, portable_binary_bytes("0.3.0", 5)).expect("write installed");
    let bundle = AppBundle::containing(&installed).expect("installed bundle");
    assert_eq!(bundle.path(), fs::canonicalize(&installed).expect("canon"));
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn portable_updater_verifies_sha256_on_stage_and_rechecks_on_install() {
    let dir = TempDir::new().expect("dir");
    let installed_path = dir.path().join("app").join(installed_binary_name());
    fs::create_dir_all(installed_path.parent().expect("parent")).expect("app dir");
    let initial = portable_binary_bytes("1.0.0", 5);
    fs::write(&installed_path, &initial).expect("write initial");

    let bundle = AppBundle::containing(&installed_path).expect("bundle");
    let server = MockServer::start().await;
    let key = ReleaseSigningKey::generate().expect("key");
    let target = UpdateTarget::for_this_build()[0];
    let next_binary = portable_binary_bytes("1.1.0", 5);
    let next_sha = digest(&next_binary);
    let next_version = Version::parse("1.1.0").expect("version");
    let payload = signing_payload(&next_version, target, next_sha, next_binary.len() as u64);
    let manifest = json!({
        "version": "1.1.0",
        "pub_date": "2026-12-24T09:00:00Z",
        "notes": "Portable update.",
        "max_schema_version": 5,
        "artifacts": {
            target.name(): {
                "url": format!("{}/pigeon-bin", server.uri()),
                "sha256": next_sha.to_string(),
                "size_bytes": next_binary.len() as u64,
                "ed25519_signature": key.sign(&payload),
            }
        }
    });

    Mock::given(path("/latest.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&manifest))
        .mount(&server)
        .await;
    Mock::given(path("/pigeon-bin"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(next_binary.clone()))
        .mount(&server)
        .await;

    let config = UpdaterConfig {
        stable_feed_url: format!("{}/latest.json", server.uri()),
        alpha_feed_url: format!("{}/alpha/latest.json", server.uri()),
        public_key: key.public_key().expect("pubkey"),
        current_version: Version::parse("1.0.0").expect("current"),
        mailbox_schema_version: 5,
        trusted_bundle_ids: TRUSTED_BUNDLE_IDS.iter().map(ToString::to_string).collect(),
        pinned_team_ids: Vec::new(),
        codesign: PathBuf::from("/usr/bin/codesign"),
        allow_http_loopback: true,
    };
    let updater = Updater::new(config, bundle).expect("updater");
    let UpdateCheck::Available(update) = updater.check(UpdateChannel::Stable).await.expect("check")
    else {
        panic!("expected update to be available");
    };

    // Tampering between stage and install must be caught by install-time SHA-256 re-verification.
    let tampered_stage = updater
        .download_and_stage(&update, |_| {})
        .await
        .expect("stage");
    let staging_dir = fs::read_dir(installed_path.parent().expect("parent"))
        .expect("list")
        .map(|entry| entry.expect("entry").path())
        .find(|entry| entry.is_dir())
        .expect("staging dir");
    let staged_file = staging_dir.join("unpacked").join(installed_binary_name());
    fs::write(&staged_file, b"tampered-after-stage").expect("tamper staged binary");
    let err = tampered_stage
        .install()
        .expect_err("tampered staged binary must fail install");
    assert!(matches!(err, UpdateError::ChecksumMismatch), "{err}");
    assert_eq!(fs::read(&installed_path).expect("unchanged"), initial);

    // Untampered stage installs and replaces the running binary cleanly.
    let staged = updater
        .download_and_stage(&update, |_| {})
        .await
        .expect("stage clean");
    staged.install().expect("install");
    assert_eq!(fs::read(&installed_path).expect("updated"), next_binary);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_appimage_self_update_verifies_signed_schema_and_rejects_tampering() {
    let dir = TempDir::new().expect("dir");
    let installed_path = dir.path().join("app/Pigeon.AppImage");
    fs::create_dir_all(installed_path.parent().expect("parent")).expect("app dir");

    let mut initial = vec![0u8; 64];
    initial[0..4].copy_from_slice(b"\x7fELF");
    initial[4..8].copy_from_slice(&[2, 1, 1, 0]);
    initial[8..11].copy_from_slice(b"AI\x02");
    initial.extend_from_slice(b"hsqsold-squashfs-image");
    fs::write(&installed_path, &initial).expect("write initial appimage");

    let mut next_appimage = vec![0u8; 64];
    next_appimage[0..4].copy_from_slice(b"\x7fELF");
    next_appimage[4..8].copy_from_slice(&[2, 1, 1, 0]);
    next_appimage[8..11].copy_from_slice(b"AI\x02");
    next_appimage.extend_from_slice(b"hsqsnew-compressed-squashfs-image");

    let bundle = AppBundle::containing(&installed_path).expect("bundle");
    let server = MockServer::start().await;
    let key = ReleaseSigningKey::generate().expect("key");
    let target = UpdateTarget::for_this_build()[0];
    let next_sha = digest(&next_appimage);
    let next_version = Version::parse("1.1.0").expect("version");
    let payload = signing_payload(&next_version, target, next_sha, next_appimage.len() as u64);
    let schema_payload = schema_signing_payload(
        &next_version,
        target,
        next_sha,
        next_appimage.len() as u64,
        5,
    );
    let schema_sig = key.sign(&schema_payload);

    let tampered_manifest = json!({
        "version": "1.1.0",
        "pub_date": "2026-12-24T09:00:00Z",
        "max_schema_version": 6,
        "artifacts": {
            target.name(): {
                "url": format!("{}/Pigeon.AppImage", server.uri()),
                "sha256": next_sha.to_string(),
                "size_bytes": next_appimage.len() as u64,
                "ed25519_signature": key.sign(&payload),
                "max_schema_version": 6,
                "max_schema_signature": schema_sig,
            }
        }
    });
    Mock::given(path("/tampered.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&tampered_manifest))
        .mount(&server)
        .await;

    let valid_manifest = json!({
        "version": "1.1.0",
        "pub_date": "2026-12-24T09:00:00Z",
        "max_schema_version": 5,
        "artifacts": {
            target.name(): {
                "url": format!("{}/Pigeon.AppImage", server.uri()),
                "sha256": next_sha.to_string(),
                "size_bytes": next_appimage.len() as u64,
                "ed25519_signature": key.sign(&payload),
                "max_schema_version": 5,
                "max_schema_signature": key.sign(&schema_payload),
            }
        }
    });
    Mock::given(path("/latest.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&valid_manifest))
        .mount(&server)
        .await;
    Mock::given(path("/Pigeon.AppImage"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(next_appimage.clone()))
        .mount(&server)
        .await;

    let tampered_updater = Updater::new(
        UpdaterConfig {
            stable_feed_url: format!("{}/tampered.json", server.uri()),
            alpha_feed_url: format!("{}/alpha/latest.json", server.uri()),
            public_key: key.public_key().expect("pubkey"),
            current_version: Version::parse("1.0.0").expect("current"),
            mailbox_schema_version: 5,
            trusted_bundle_ids: TRUSTED_BUNDLE_IDS.iter().map(ToString::to_string).collect(),
            pinned_team_ids: Vec::new(),
            codesign: PathBuf::from("/usr/bin/codesign"),
            allow_http_loopback: true,
        },
        bundle.clone(),
    )
    .expect("tampered updater");
    let err = tampered_updater
        .check(UpdateChannel::Stable)
        .await
        .expect_err("tampered artifact max_schema_version must fail signature verification");
    assert!(matches!(err, UpdateError::SignatureMismatch), "{err}");

    let updater = Updater::new(
        UpdaterConfig {
            stable_feed_url: format!("{}/latest.json", server.uri()),
            alpha_feed_url: format!("{}/alpha/latest.json", server.uri()),
            public_key: key.public_key().expect("pubkey"),
            current_version: Version::parse("1.0.0").expect("current"),
            mailbox_schema_version: 5,
            trusted_bundle_ids: TRUSTED_BUNDLE_IDS.iter().map(ToString::to_string).collect(),
            pinned_team_ids: Vec::new(),
            codesign: PathBuf::from("/usr/bin/codesign"),
            allow_http_loopback: true,
        },
        bundle,
    )
    .expect("updater");
    let UpdateCheck::Available(update) = updater.check(UpdateChannel::Stable).await.expect("check")
    else {
        panic!("expected AppImage update to be available");
    };
    let staged = updater
        .download_and_stage(&update, |_| {})
        .await
        .expect("stage AppImage");
    staged.install().expect("install AppImage");
    assert_eq!(fs::read(&installed_path).expect("updated"), next_appimage);
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn portable_updater_unpacks_packaged_release_archive_from_signed_multi_os_manifest() {
    let dir = TempDir::new().expect("dir");
    let installed_path = dir.path().join("app").join(installed_binary_name());
    fs::create_dir_all(installed_path.parent().expect("parent")).expect("app dir");
    fs::write(&installed_path, portable_binary_bytes("0.2.3", 5)).expect("write initial");

    let target = UpdateTarget::for_this_build()[0];
    let next_version = Version::parse("0.3.0").expect("version");
    let next_binary = portable_binary_bytes("0.3.0", 5);
    let package_name = format!("Pigeon-0.3.0-{}", target.name());
    let stage_root = dir.path().join("stage");
    let pkg_dir = stage_root.join(&package_name);
    fs::create_dir_all(&pkg_dir).expect("pkg dir");
    fs::write(pkg_dir.join(installed_binary_name()), &next_binary).expect("write packaged bin");
    fs::write(pkg_dir.join("LICENSE"), b"MIT").expect("license");

    let (archive_name, archive_path) = if cfg!(windows) {
        let name = format!("{package_name}.zip");
        let path = dir.path().join(&name);
        let tar_bin = std::env::var_os("SystemRoot")
            .or_else(|| std::env::var_os("SYSTEMROOT"))
            .map(|root| PathBuf::from(root).join("System32").join("tar.exe"))
            .filter(|candidate| candidate.is_file())
            .unwrap_or_else(|| PathBuf::from("tar"));
        let output = Command::new(tar_bin)
            .args(["-a", "-cf"])
            .arg(&path)
            .arg("-C")
            .arg(&stage_root)
            .arg(&package_name)
            .output()
            .expect("create windows zip");
        assert!(
            output.status.success(),
            "tar -a -cf failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        (name, path)
    } else {
        fs::write(
            pkg_dir.join("Pigeon.desktop"),
            b"[Desktop Entry]\nName=Pigeon\n",
        )
        .expect("desktop");
        fs::write(pkg_dir.join("pigeon.svg"), b"<svg/>").expect("svg");
        let name = format!("{package_name}.tar.gz");
        let path = dir.path().join(&name);
        let output = Command::new("tar")
            .args(["-czf"])
            .arg(&path)
            .arg("-C")
            .arg(&stage_root)
            .arg(&package_name)
            .output()
            .expect("create linux tar.gz");
        assert!(
            output.status.success(),
            "tar -czf failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        (name, path)
    };

    let archive_bytes = fs::read(&archive_path).expect("read archive");
    let archive_sha = digest(&archive_bytes);
    let key = ReleaseSigningKey::generate().expect("key");
    let payload = signing_payload(
        &next_version,
        target,
        archive_sha,
        archive_bytes.len() as u64,
    );
    let schema_payload = schema_signing_payload(
        &next_version,
        target,
        archive_sha,
        archive_bytes.len() as u64,
        5,
    );

    let server = MockServer::start().await;
    let dummy_sha = digest(b"other-platform");
    let mac_payload = signing_payload(&next_version, UpdateTarget::MacosAarch64, dummy_sha, 14);
    let mac_schema =
        schema_signing_payload(&next_version, UpdateTarget::MacosAarch64, dummy_sha, 14, 5);
    let manifest = json!({
        "version": "0.3.0",
        "pub_date": "2026-12-30T00:00:00Z",
        "notes": "Multi-OS release.",
        "min_macos_version": "14.0",
        "max_schema_version": 5,
        "artifacts": {
            "macos-aarch64": {
                "url": format!("{}/Pigeon-0.3.0-macos-aarch64.zip", server.uri()),
                "sha256": dummy_sha.to_string(),
                "size_bytes": 14,
                "ed25519_signature": key.sign(&mac_payload),
                "max_schema_version": 5,
                "max_schema_signature": key.sign(&mac_schema),
            },
            target.name(): {
                "url": format!("{}/{archive_name}", server.uri()),
                "sha256": archive_sha.to_string(),
                "size_bytes": archive_bytes.len() as u64,
                "ed25519_signature": key.sign(&payload),
                "max_schema_version": 5,
                "max_schema_signature": key.sign(&schema_payload),
            }
        }
    });

    Mock::given(path("/latest.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&manifest))
        .mount(&server)
        .await;
    Mock::given(path(format!("/{archive_name}")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(archive_bytes))
        .mount(&server)
        .await;

    let bundle = AppBundle::containing(&installed_path).expect("bundle");
    let config = UpdaterConfig {
        stable_feed_url: format!("{}/latest.json", server.uri()),
        alpha_feed_url: format!("{}/alpha/latest.json", server.uri()),
        public_key: key.public_key().expect("pubkey"),
        current_version: Version::parse("0.2.3").expect("current"),
        mailbox_schema_version: 5,
        trusted_bundle_ids: TRUSTED_BUNDLE_IDS.iter().map(ToString::to_string).collect(),
        pinned_team_ids: Vec::new(),
        codesign: PathBuf::from("/usr/bin/codesign"),
        allow_http_loopback: true,
    };
    let updater = Updater::new(config, bundle).expect("updater");
    let UpdateCheck::Available(update) = updater.check(UpdateChannel::Stable).await.expect("check")
    else {
        panic!("expected multi-OS update to be offered");
    };
    let staged = updater
        .download_and_stage(&update, |_| {})
        .await
        .expect("stage packaged archive");
    staged.install().expect("install packaged archive");
    assert_eq!(fs::read(&installed_path).expect("installed"), next_binary);
}

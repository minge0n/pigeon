#![cfg(target_os = "macos")]

mod support;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use pigeon_updater::{
    AppBundle, AvailableUpdate, DEFAULT_UPDATER_PUBLIC_KEY, IncompatibleMailbox, InstallBlocker,
    UpdateChannel, UpdateCheck, UpdateError, UpdateTarget, Updater, UpdaterConfig,
    resolve_current_version,
};
use support::{
    BUNDLE_ID, Fixture, build_app, release_archive, set_max_schema_version, sign_app,
    sign_app_as_team, sign_app_with_forged_team, zip_app,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wiremock::ResponseTemplate;

async fn find_update(updater: &Updater) -> AvailableUpdate {
    match updater.check(UpdateChannel::Stable).await.expect("check") {
        UpdateCheck::Available(update) => update,
        other => panic!("expected an update, got {other:?}"),
    }
}

async fn stage_error(fixture: &Fixture) -> UpdateError {
    let updater = fixture.updater();
    let update = find_update(&updater).await;
    updater
        .download_and_stage(&update, |_| {})
        .await
        .expect_err("the update must be rejected")
}

fn artifact_name() -> &'static str {
    UpdateTarget::for_this_build()[0].name()
}

#[tokio::test]
async fn a_newer_release_is_downloaded_verified_and_swapped_in() {
    let fixture = Fixture::new().await;
    let archive = release_archive("1.1.0");
    fixture.publish("1.1.0", &archive).await;
    let updater = fixture.updater();

    let update = find_update(&updater).await;
    assert_eq!(update.version.to_string(), "1.1.0");
    assert_eq!(update.notes, "Faster sync.");

    let progress = Mutex::new(Vec::new());
    let staged = updater
        .download_and_stage(&update, |step| progress.lock().expect("lock").push(step))
        .await
        .expect("stage");
    let progress = progress.into_inner().expect("progress");
    assert!(progress.is_sorted_by_key(|step| step.downloaded_bytes));
    assert_eq!(progress.first().expect("start").downloaded_bytes, 0);
    let last = progress.last().expect("end");
    assert_eq!(last.downloaded_bytes, archive.len() as u64);
    assert!(last.is_downloaded());

    assert_eq!(
        fixture.installed_version(),
        "1.0.0",
        "staging changes nothing"
    );
    let staging = fixture
        .application_folder_entries()
        .into_iter()
        .find(|name| name != "Pigeon.app")
        .expect("staging folder on the same volume");
    let staging_mode = fs::metadata(fixture.applications.path().join(staging))
        .expect("staging folder")
        .permissions()
        .mode();
    assert_eq!(staging_mode & 0o777, 0o700);

    let installed = staged.install().expect("install");
    assert_eq!(installed, fixture.bundle());
    assert_eq!(fixture.installed_version(), "1.1.0");
    assert_eq!(
        fixture.application_folder_entries(),
        ["Pigeon.app"],
        "the backup and the staging folder are gone"
    );
}

#[tokio::test]
async fn releases_that_are_not_newer_are_ignored() {
    for version in ["0.9.9", "1.0.0-beta.2", "1.0.0", "1.0.0+build.7"] {
        let fixture = Fixture::new().await;
        fixture
            .serve_manifest(&fixture.manifest(version, b"never downloaded"))
            .await;
        let check = fixture
            .updater()
            .check(UpdateChannel::Stable)
            .await
            .expect("check");
        assert_eq!(check, UpdateCheck::UpToDate, "{version}");
    }
}

#[tokio::test]
async fn a_release_for_a_newer_macos_is_reported_but_not_offered() {
    let fixture = Fixture::new().await;
    let mut manifest = fixture.manifest("2.0.0", b"never downloaded");
    manifest["min_macos_version"] = "99.1".into();
    fixture.serve_manifest(&manifest).await;

    let check = fixture
        .updater()
        .check(UpdateChannel::Stable)
        .await
        .expect("check");
    assert_eq!(
        check,
        UpdateCheck::NeedsNewerMacOs {
            version: "2.0.0".parse().expect("version"),
            minimum: "99.1".parse().expect("macOS version"),
        }
    );
}

#[tokio::test]
async fn a_universal_archive_serves_macs_without_a_native_one() {
    let fixture = Fixture::new().await;
    let archive = b"universal";
    let mut manifest = fixture.manifest("1.1.0", archive);
    let artifacts = manifest["artifacts"].as_object_mut().expect("artifacts");
    let mut artifact = artifacts.remove(artifact_name()).expect("artifact");
    let payload = pigeon_updater::signing_payload(
        &"1.1.0".parse().expect("version"),
        UpdateTarget::MacosUniversal,
        support::sha256(archive),
        archive.len() as u64,
    );
    artifact["ed25519_signature"] = fixture.key.sign(&payload).into();
    artifacts.insert("windows-x86_64".to_string(), artifact.clone());
    artifacts.insert("macos-universal".to_string(), artifact);
    fixture.serve_manifest(&manifest).await;
    let update = find_update(&fixture.updater()).await;
    assert_eq!(update.size_bytes(), archive.len() as u64);

    let fixture = Fixture::new().await;
    let mut manifest = fixture.manifest("1.1.0", archive);
    manifest["artifacts"] = serde_json::json!({});
    fixture.serve_manifest(&manifest).await;
    let error = fixture
        .updater()
        .check(UpdateChannel::Stable)
        .await
        .expect_err("no archive");
    assert!(matches!(error, UpdateError::NoArtifact(_)), "{error}");
}

#[tokio::test]
async fn a_manifest_that_the_trusted_key_did_not_sign_is_rejected() {
    let archive = b"archive";

    let fixture = Fixture::new().await;
    let stranger = Fixture::new().await;
    fixture
        .serve_manifest(&stranger.manifest("1.1.0", archive))
        .await;
    let error = fixture
        .updater()
        .check(UpdateChannel::Stable)
        .await
        .expect_err("wrong key");
    assert!(matches!(error, UpdateError::SignatureMismatch), "{error}");

    let tampered_fields = [
        ("sha256", "0".repeat(64).into()),
        ("size_bytes", 8.into()),
        ("ed25519_signature", "not a signature".into()),
    ];
    for (field, value) in tampered_fields {
        let fixture = Fixture::new().await;
        let mut manifest = fixture.manifest("1.1.0", archive);
        manifest["artifacts"][artifact_name()][field] = value;
        fixture.serve_manifest(&manifest).await;
        let error = fixture
            .updater()
            .check(UpdateChannel::Stable)
            .await
            .expect_err(field);
        assert!(
            matches!(error, UpdateError::SignatureMismatch),
            "{field}: {error}"
        );
    }

    let fixture = Fixture::new().await;
    let mut old_release_as_new = fixture.manifest("0.9.0", archive);
    old_release_as_new["version"] = "1.1.0".into();
    fixture.serve_manifest(&old_release_as_new).await;
    let error = fixture
        .updater()
        .check(UpdateChannel::Stable)
        .await
        .expect_err("downgrade");
    assert!(matches!(error, UpdateError::SignatureMismatch), "{error}");
}

#[tokio::test]
async fn an_archive_that_differs_from_its_signed_hash_is_never_unpacked() {
    let archive = release_archive("1.1.0");

    let fixture = Fixture::new().await;
    let mut flipped = archive.clone();
    flipped[archive.len() / 2] ^= 1;
    fixture
        .serve_manifest(&fixture.manifest("1.1.0", &archive))
        .await;
    fixture.serve_archive(&flipped).await;
    let error = stage_error(&fixture).await;
    assert!(matches!(error, UpdateError::ChecksumMismatch), "{error}");
    fixture.assert_untouched();

    for served in [
        &archive[..archive.len() - 1],
        &[&archive[..], b"!"].concat(),
    ] {
        let fixture = Fixture::new().await;
        fixture
            .serve_manifest(&fixture.manifest("1.1.0", &archive))
            .await;
        fixture.serve_archive(served).await;
        let error = stage_error(&fixture).await;
        assert!(matches!(error, UpdateError::SizeMismatch { .. }), "{error}");
        fixture.assert_untouched();
    }
}

#[tokio::test]
async fn a_download_without_a_length_stops_at_the_signed_size() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let endless_server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut request = [0; 4096];
        let _ = stream.read(&mut request).await;
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
            .await;
        while stream.write_all(b"4\r\nabcd\r\n").await.is_ok() {}
    });

    let fixture = Fixture::new().await;
    let mut manifest = fixture.manifest("1.1.0", b"0123456789");
    manifest["artifacts"][artifact_name()]["url"] = format!("http://{address}/Pigeon.zip").into();
    fixture.serve_manifest(&manifest).await;

    let error = tokio::time::timeout(Duration::from_secs(20), stage_error(&fixture))
        .await
        .expect("the updater hangs up");
    assert!(
        matches!(error, UpdateError::SizeMismatch { expected: 10, .. }),
        "{error}"
    );
    fixture.assert_untouched();
    endless_server.await.expect("server saw the hang-up");
}

/// Publishes a release whose archive and signature are valid but whose app was changed by `spoil`.
async fn stage_spoiled_app(spoil: impl FnOnce(&Path)) -> UpdateError {
    let folder = TempDir::new().expect("release folder");
    let app = build_app(folder.path(), "1.1.0");
    spoil(&app);
    let fixture = Fixture::new().await;
    fixture.publish("1.1.0", &zip_app(&app)).await;
    let error = stage_error(&fixture).await;
    fixture.assert_untouched();
    error
}

#[tokio::test]
async fn an_app_without_a_trusted_code_signature_is_rejected() {
    let error = stage_spoiled_app(|_unsigned| {}).await;
    assert!(matches!(error, UpdateError::CodeSignature(_)), "{error}");

    let error = stage_spoiled_app(|app| {
        sign_app(app, BUNDLE_ID);
        fs::write(app.join("Contents/Resources/notes.txt"), "changed").expect("tamper");
    })
    .await;
    assert!(matches!(error, UpdateError::CodeSignature(_)), "{error}");

    let error = stage_spoiled_app(|app| sign_app(app, "com.example.pigeon")).await;
    assert!(
        matches!(error, UpdateError::UntrustedIdentity(_)),
        "{error}"
    );
}

const TEAM_A: &str = "TEAMAAAAAA";
const TEAM_B: &str = "TEAMBBBBBB";

/// Pigeon 1.0.0 signed by Apple team A, and an offer of 1.1.0 whose app `sign` signs.
async fn team_a_install_with_release(sign: impl FnOnce(&Path)) -> Fixture {
    let fixture = Fixture::new().await;
    sign_app_as_team(&fixture.installed, BUNDLE_ID, TEAM_A);
    let folder = TempDir::new().expect("release folder");
    let app = build_app(folder.path(), "1.1.0");
    sign(&app);
    fixture.publish("1.1.0", &zip_app(&app)).await;
    fixture
}

#[tokio::test]
async fn an_app_signed_by_team_a_updates_to_a_release_signed_by_team_b() {
    let fixture = team_a_install_with_release(|app| sign_app_as_team(app, BUNDLE_ID, TEAM_B)).await;
    let updater = fixture.updater();
    let update = find_update(&updater).await;
    let staged = updater
        .download_and_stage(&update, |_| {})
        .await
        .expect("another Apple team may sign the update");
    staged.install().expect("install");
    assert_eq!(fixture.installed_version(), "1.1.0");
}

#[tokio::test]
async fn an_app_signed_by_apple_never_accepts_a_release_without_an_apple_signature() {
    let unsigned = |_: &Path| {};
    let ad_hoc = |app: &Path| sign_app(app, BUNDLE_ID);
    let forged_team = |app: &Path| sign_app_with_forged_team(app, TEAM_A);
    for fixture in [
        team_a_install_with_release(unsigned).await,
        team_a_install_with_release(ad_hoc).await,
        team_a_install_with_release(forged_team).await,
    ] {
        let error = stage_error(&fixture).await;
        assert!(matches!(error, UpdateError::CodeSignature(_)), "{error}");
        fixture.assert_untouched();
    }
}

#[tokio::test]
async fn a_team_change_does_not_excuse_a_wrong_identifier_or_a_wrong_release_key() {
    let fixture =
        team_a_install_with_release(|app| sign_app_as_team(app, "com.example.pigeon", TEAM_B))
            .await;
    let error = stage_error(&fixture).await;
    assert!(
        matches!(error, UpdateError::UntrustedIdentity(_)),
        "{error}"
    );
    fixture.assert_untouched();

    let fixture = team_a_install_with_release(|app| sign_app_as_team(app, BUNDLE_ID, TEAM_B)).await;
    let stranger = pigeon_updater::ReleaseSigningKey::generate().expect("key");
    let config = UpdaterConfig {
        public_key: stranger.public_key().expect("public key"),
        ..fixture.config()
    };
    let updater = Updater::new(config, fixture.bundle()).expect("updater");
    let error = updater
        .check(UpdateChannel::Stable)
        .await
        .expect_err("signed with another key");
    assert!(matches!(error, UpdateError::SignatureMismatch), "{error}");
}

#[tokio::test]
async fn pinned_teams_are_the_only_ones_that_may_sign_an_update() {
    async fn update_with_pin(
        pinned_team_id: &str,
        sign: impl FnOnce(&Path),
    ) -> Result<(), UpdateError> {
        let fixture = team_a_install_with_release(sign).await;
        let config = UpdaterConfig {
            pinned_team_ids: vec![pinned_team_id.to_string()],
            ..fixture.config()
        };
        let updater = Updater::new(config, fixture.bundle()).expect("updater");
        let update = find_update(&updater).await;
        updater.download_and_stage(&update, |_| {}).await.map(drop)
    }

    update_with_pin(TEAM_B, |app| sign_app_as_team(app, BUNDLE_ID, TEAM_B))
        .await
        .expect("the pinned team");

    let error = update_with_pin(TEAM_B, |app| sign_app_as_team(app, BUNDLE_ID, TEAM_A))
        .await
        .expect_err("the running app's team is not pinned");
    assert!(
        matches!(error, UpdateError::UntrustedIdentity(_)),
        "{error}"
    );

    let error = update_with_pin(TEAM_B, |app| sign_app_with_forged_team(app, TEAM_B))
        .await
        .expect_err("a forged team");
    assert!(matches!(error, UpdateError::CodeSignature(_)), "{error}");
}

#[tokio::test]
async fn an_archive_without_a_usable_pigeon_app_is_rejected() {
    let missing_program = stage_spoiled_app(|app| {
        fs::rename(
            app.join("Contents/MacOS/pigeon"),
            app.join("Contents/MacOS/other"),
        )
        .expect("rename program");
    })
    .await;
    let escaping_link = stage_spoiled_app(|app| {
        symlink("/etc", app.join("Contents/Resources/etc")).expect("link");
        sign_app(app, BUNDLE_ID);
    })
    .await;
    let old_version_inside = stage_spoiled_app(|app| {
        fs::remove_dir_all(app).expect("remove");
        let old = build_app(app.parent().expect("folder"), "1.0.0");
        sign_app(&old, BUNDLE_ID);
    })
    .await;
    for (error, reason) in [
        (missing_program, "no Contents/MacOS/pigeon"),
        (escaping_link, "points outside the app"),
        (old_version_inside, "the app inside is 1.0.0"),
    ] {
        let UpdateError::InvalidBundle(message) = &error else {
            panic!("{error}");
        };
        assert!(message.contains(reason), "{message}");
    }
}

#[tokio::test]
async fn a_staged_app_that_changed_while_waiting_is_not_installed() {
    let fixture = Fixture::new().await;
    fixture.publish("1.1.0", &release_archive("1.1.0")).await;
    let updater = fixture.updater();
    let update = find_update(&updater).await;
    let staged = updater
        .download_and_stage(&update, |_| {})
        .await
        .expect("stage");

    let staging = fs::read_dir(fixture.applications.path())
        .expect("list")
        .map(|entry| entry.expect("entry").path())
        .find(|path| *path != fixture.installed)
        .expect("staging folder");
    let resource = staging.join("unpacked/Pigeon.app/Contents/Resources/notes.txt");
    fs::write(resource, "changed").expect("tamper");

    let error = staged.install().expect_err("tampered");
    assert!(matches!(error, UpdateError::CodeSignature(_)), "{error}");
    fixture.assert_untouched();
}

#[tokio::test]
async fn cancelling_a_download_leaves_nothing_behind() {
    let fixture = Fixture::new().await;
    let archive = release_archive("1.1.0");
    fixture
        .serve_manifest(&fixture.manifest("1.1.0", &archive))
        .await;
    let slow = ResponseTemplate::new(200)
        .set_body_bytes(archive)
        .set_delay(Duration::from_secs(60));
    fixture.serve("/Pigeon.zip", slow).await;
    let updater = fixture.updater();
    let update = find_update(&updater).await;

    let download = updater.download_and_stage(&update, |_| {});
    tokio::time::timeout(Duration::from_millis(200), download)
        .await
        .expect_err("still waiting for the server");
    fixture.assert_untouched();
}

#[tokio::test]
async fn github_style_redirects_work_and_insecure_ones_do_not() {
    let fixture = Fixture::new().await;
    let archive = release_archive("1.1.0");
    let redirect_to = |target: String| ResponseTemplate::new(302).insert_header("Location", target);
    let objects = |name: &str| format!("{}/objects/{name}", fixture.server.uri());
    let manifest = fixture.manifest("1.1.0", &archive);
    fixture
        .serve("/latest.json", redirect_to(objects("latest.json")))
        .await;
    fixture
        .serve(
            "/objects/latest.json",
            ResponseTemplate::new(200).set_body_json(&manifest),
        )
        .await;
    fixture
        .serve("/Pigeon.zip", redirect_to(objects("Pigeon.zip")))
        .await;
    fixture
        .serve(
            "/objects/Pigeon.zip",
            ResponseTemplate::new(200).set_body_bytes(archive),
        )
        .await;
    let updater = fixture.updater();
    let update = find_update(&updater).await;
    updater
        .download_and_stage(&update, |_| {})
        .await
        .expect("both redirects are followed");

    let fixture = Fixture::new().await;
    let insecure = redirect_to("http://example.com/latest.json".to_string());
    fixture.serve("/latest.json", insecure).await;
    let error = fixture
        .updater()
        .check(UpdateChannel::Stable)
        .await
        .expect_err("insecure");
    assert!(matches!(error, UpdateError::RedirectBlocked(_)), "{error}");
}

#[tokio::test]
async fn every_update_url_must_use_https() {
    let fixture = Fixture::new().await;
    let with_feeds = |stable_feed_url: &str, alpha_feed_url: &str, allow_http_loopback| {
        let config = UpdaterConfig {
            stable_feed_url: stable_feed_url.to_string(),
            alpha_feed_url: alpha_feed_url.to_string(),
            allow_http_loopback,
            ..fixture.config()
        };
        Updater::new(config, fixture.bundle())
    };
    let secure = pigeon_updater::DEFAULT_FEED_URL;
    with_feeds(secure, secure, false).expect("https feeds");
    for (feed_url, allow_http_loopback) in [
        ("http://127.0.0.1:8080/latest.json", false),
        ("http://example.com/latest.json", true),
        ("file:///tmp/latest.json", true),
        ("not a url", true),
    ] {
        for (stable, alpha) in [(feed_url, secure), (secure, feed_url)] {
            let error = with_feeds(stable, alpha, allow_http_loopback).expect_err(feed_url);
            assert!(matches!(error, UpdateError::InsecureUrl(_)), "{error}");
        }
    }

    let mut manifest = fixture.manifest("1.1.0", b"archive");
    manifest["artifacts"][artifact_name()]["url"] = "http://example.com/Pigeon.zip".into();
    fixture.serve_manifest(&manifest).await;
    let error = fixture
        .updater()
        .check(UpdateChannel::Stable)
        .await
        .expect_err("http archive");
    assert!(matches!(error, UpdateError::InsecureUrl(_)), "{error}");
}

#[tokio::test]
async fn an_unusable_feed_is_an_error_not_an_update() {
    let fixture = Fixture::new().await;
    let error = fixture
        .updater()
        .check(UpdateChannel::Stable)
        .await
        .expect_err("no release yet");
    assert!(matches!(error, UpdateError::HttpStatus(404)), "{error}");

    for body in [
        "{",
        r#"{"version":"one","pub_date":"2026-12-24T09:00:00Z","artifacts":{}}"#,
    ] {
        let fixture = Fixture::new().await;
        let response = ResponseTemplate::new(200).set_body_string(body);
        fixture.serve("/latest.json", response).await;
        let error = fixture
            .updater()
            .check(UpdateChannel::Stable)
            .await
            .expect_err(body);
        assert!(matches!(error, UpdateError::InvalidManifest(_)), "{error}");
    }
}

#[test]
fn a_copy_that_cannot_replace_itself_says_why() {
    let folder = TempDir::new().expect("folder");
    let program = |app: &Path| app.join("Contents/MacOS/pigeon");

    let bare = folder.path().join("pigeon");
    fs::write(&bare, "").expect("bare program");
    assert_eq!(
        AppBundle::containing(&bare),
        Err(InstallBlocker::NotBundled)
    );

    let writable = folder.path().join("Applications");
    fs::create_dir(&writable).expect("folder");
    let app = AppBundle::containing(&program(&build_app(&writable, "1.0.0"))).expect("bundle");
    assert_eq!(app.install_blocker(), None);

    fs::set_permissions(&writable, fs::Permissions::from_mode(0o555)).expect("read-only");
    assert_eq!(
        app.install_blocker(),
        Some(InstallBlocker::ReadOnlyLocation)
    );
    fs::set_permissions(&writable, fs::Permissions::from_mode(0o755)).expect("writable");

    let translocated = folder.path().join("AppTranslocation/6A1F/d");
    fs::create_dir_all(&translocated).expect("folder");
    let app = AppBundle::containing(&program(&build_app(&translocated, "1.0.0"))).expect("bundle");
    assert_eq!(app.install_blocker(), Some(InstallBlocker::AppTranslocated));
}

#[tokio::test]
async fn a_read_only_app_is_never_downloaded_over() {
    let fixture = Fixture::new().await;
    fixture.publish("1.1.0", &release_archive("1.1.0")).await;
    let set_mode = |mode| {
        fs::set_permissions(
            fixture.applications.path(),
            fs::Permissions::from_mode(mode),
        )
        .expect("chmod")
    };
    set_mode(0o555);
    let error = stage_error(&fixture).await;
    set_mode(0o755);
    assert!(
        matches!(
            error,
            UpdateError::Blocked(InstallBlocker::ReadOnlyLocation)
        ),
        "{error}"
    );
    let requests = fixture.server.received_requests().await.expect("requests");
    assert!(
        requests
            .iter()
            .all(|request| request.url.path() != "/Pigeon.zip")
    );
}

#[tokio::test]
async fn leftovers_of_a_dead_process_are_deleted_and_nothing_else() {
    let fixture = Fixture::new().await;
    let mut finished = std::process::Command::new("/usr/bin/true")
        .spawn()
        .expect("spawn");
    let dead = finished.id();
    finished.wait().expect("wait");
    let alive = std::process::id();
    let folder = fixture.applications.path();
    let abandoned = [
        format!(".Pigeon.app.update-{dead}-x1"),
        format!(".Pigeon.app.backup-{dead}"),
    ];
    let kept = [
        format!(".Pigeon.app.update-{alive}-x1"),
        ".Pigeon.app.update-1-owned-by-root".to_string(),
        ".Pigeon.app.backup-notes".to_string(),
        format!(".Other.app.backup-{dead}"),
    ];
    for name in abandoned.iter().chain(&kept) {
        fs::create_dir_all(folder.join(name).join("Contents")).expect("leftover");
    }

    fixture.updater().remove_leftovers().expect("clean up");
    let mut entries = fixture.application_folder_entries();
    entries.sort();
    let mut expected = kept.to_vec();
    expected.push("Pigeon.app".to_string());
    expected.sort();
    assert_eq!(entries, expected);
}

#[test]
fn a_packaged_app_carries_its_feeds_key_and_pinned_teams() {
    let folder = TempDir::new().expect("folder");
    let app = build_app(folder.path(), "1.0.0");
    let bundle = AppBundle::containing(&app.join("Contents/MacOS/pigeon")).expect("bundle");
    let config = || UpdaterConfig::from_bundle(&bundle, None, 3, &[BUNDLE_ID]);
    let defaults = config().expect("config");
    assert_eq!(defaults.stable_feed_url, pigeon_updater::DEFAULT_FEED_URL);
    assert_eq!(
        defaults.alpha_feed_url,
        pigeon_updater::DEFAULT_ALPHA_FEED_URL
    );
    assert_eq!(
        defaults.public_key,
        DEFAULT_UPDATER_PUBLIC_KEY.parse().expect("default key")
    );
    assert_eq!(defaults.codesign, Path::new("/usr/bin/codesign"));
    assert!(defaults.pinned_team_ids.is_empty());

    let plist = app.join("Contents/Info.plist");
    let set = |args: &[&str]| {
        let plist = plist.to_str().expect("path");
        support::run("/usr/bin/plutil", &[args, &[plist]].concat());
    };
    let key = pigeon_updater::ReleaseSigningKey::generate()
        .and_then(|key| key.public_key())
        .expect("key");
    set(&[
        "-insert",
        "PigeonUpdaterPublicKey",
        "-string",
        &key.to_base64(),
    ]);
    set(&[
        "-insert",
        "PigeonUpdateFeedURL",
        "-string",
        "https://example.com/feed.json",
    ]);
    set(&[
        "-insert",
        "PigeonAlphaUpdateFeedURL",
        "-string",
        "https://example.com/alpha.json",
    ]);
    set(&[
        "-insert",
        "PigeonTrustedTeamIDs",
        "-json",
        &format!(r#"["{TEAM_A}"]"#),
    ]);
    let custom = config().expect("config");
    assert_eq!(custom.public_key, key);
    assert_eq!(custom.stable_feed_url, "https://example.com/feed.json");
    assert_eq!(custom.alpha_feed_url, "https://example.com/alpha.json");
    assert_eq!(custom.pinned_team_ids, [TEAM_A]);
    assert!(!custom.allow_http_loopback);
}

const ALPHA: &str = "1.0.1-alpha.150";

async fn requested_paths(fixture: &Fixture) -> Vec<String> {
    let requests = fixture.server.received_requests().await.expect("requests");
    requests
        .iter()
        .map(|request| request.url.path().to_string())
        .collect()
}

#[tokio::test]
async fn the_stable_channel_never_reads_the_alpha_feed() {
    let fixture = Fixture::new().await;
    fixture
        .serve_alpha_manifest(&fixture.manifest("1.0.1-alpha.151", b"alpha"))
        .await;
    fixture
        .serve_manifest(&fixture.manifest("1.0.0", b"stable"))
        .await;
    let check = fixture.updater().check(UpdateChannel::Stable).await;
    assert_eq!(check.expect("check"), UpdateCheck::UpToDate);
    assert_eq!(requested_paths(&fixture).await, ["/latest.json"]);
}

#[tokio::test]
async fn the_alpha_channel_offers_the_highest_version_of_both_feeds() {
    for (running, alpha, stable, expected) in [
        ("1.0.0", "1.0.1-alpha.151", "1.0.0", Some("1.0.1-alpha.151")),
        (ALPHA, "1.0.1-alpha.151", "1.0.1", Some("1.0.1")),
        (
            "1.0.1-alpha.99",
            "1.0.1-alpha.100",
            "1.0.0",
            Some("1.0.1-alpha.100"),
        ),
        (ALPHA, ALPHA, "1.0.0", None),
    ] {
        let fixture = Fixture::with_installed(running).await;
        fixture
            .serve_alpha_manifest(&fixture.manifest(alpha, b"alpha"))
            .await;
        fixture
            .serve_manifest(&fixture.manifest(stable, b"stable"))
            .await;
        let check = fixture.updater().check(UpdateChannel::Alpha).await;
        let offered = match check.expect("check") {
            UpdateCheck::Available(update) => {
                assert!(!update.is_channel_switch);
                Some(update.version.to_string())
            }
            UpdateCheck::UpToDate => None,
            other => panic!("{other:?}"),
        };
        assert_eq!(offered.as_deref(), expected, "{running} {alpha} {stable}");
    }
}

#[tokio::test]
async fn one_broken_feed_does_not_hide_a_release_on_the_other() {
    let stranger = Fixture::new().await;
    let forged = stranger.manifest("9.0.0", b"forged");
    let offered = async |fixture: &Fixture| {
        let check = fixture.updater().check(UpdateChannel::Alpha).await;
        match check.expect("check") {
            UpdateCheck::Available(update) => update.version.to_string(),
            other => panic!("{other:?}"),
        }
    };

    let fixture = Fixture::with_installed(ALPHA).await;
    fixture.serve_alpha_manifest(&forged).await;
    fixture
        .serve_manifest(&fixture.manifest("1.0.1", b"stable"))
        .await;
    assert_eq!(offered(&fixture).await, "1.0.1");

    let fixture = Fixture::with_installed(ALPHA).await;
    fixture
        .serve_alpha_manifest(&fixture.manifest("1.0.1-alpha.151", b"alpha"))
        .await;
    fixture.serve_manifest(&forged).await;
    assert_eq!(offered(&fixture).await, "1.0.1-alpha.151");

    let fixture = Fixture::with_installed(ALPHA).await;
    fixture
        .serve_alpha_manifest(&fixture.manifest("1.0.1-alpha.151", b"alpha"))
        .await;
    assert_eq!(offered(&fixture).await, "1.0.1-alpha.151", "Stable is 404");

    let fixture = Fixture::with_installed(ALPHA).await;
    fixture
        .serve_manifest(&fixture.manifest("1.0.1", b"stable"))
        .await;
    let closed_port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("port");
    let config = UpdaterConfig {
        alpha_feed_url: format!("http://{closed_port}/latest.json"),
        ..fixture.config()
    };
    let updater = Updater::new(config, fixture.bundle()).expect("updater");
    let check = updater.check(UpdateChannel::Alpha).await.expect("check");
    assert!(matches!(check, UpdateCheck::Available(_)), "{check:?}");

    let fixture = Fixture::with_installed(ALPHA).await;
    let check = fixture.updater().check(UpdateChannel::Alpha).await;
    check.expect_err("both feeds are missing");
}

#[tokio::test]
async fn a_release_this_mac_cannot_use_does_not_hide_a_lower_one_that_it_can() {
    let fixture = Fixture::with_installed(ALPHA).await;
    fixture
        .serve_alpha_manifest(&fixture.manifest("1.0.1-alpha.151", b"alpha"))
        .await;
    let mut stable = fixture.manifest("1.0.1", b"stable");
    stable["min_macos_version"] = "99.0".into();
    fixture.serve_manifest(&stable).await;
    let check = fixture.updater().check(UpdateChannel::Alpha).await;
    let UpdateCheck::Available(update) = check.expect("check") else {
        panic!("the alpha must be offered");
    };
    assert_eq!(update.version.to_string(), "1.0.1-alpha.151");
}

#[test]
fn the_running_version_comes_from_the_override_then_the_bundle_then_the_program() {
    let folder = TempDir::new().expect("folder");
    let app = build_app(folder.path(), ALPHA);
    let bundle = AppBundle::containing(&app.join("Contents/MacOS/pigeon")).expect("bundle");
    let version = |version_override, bundle| {
        resolve_current_version(version_override, bundle)
            .expect("version")
            .to_string()
    };
    assert_eq!(version(None, Some(&bundle)), ALPHA);
    assert_eq!(version(Some("0.9.0"), Some(&bundle)), "0.9.0");
    assert_eq!(version(None, None), env!("CARGO_PKG_VERSION"));

    let config = UpdaterConfig::from_bundle(&bundle, None, 3, &[BUNDLE_ID]).expect("config");
    assert_eq!(config.current_version.to_string(), ALPHA);
}

#[tokio::test]
async fn an_alpha_build_goes_back_to_a_lower_stable_release() {
    let fixture = Fixture::with_installed(ALPHA).await;
    fixture.publish("1.0.0", &release_archive("1.0.0")).await;
    let updater = fixture.updater();
    let update = find_update(&updater).await;
    assert_eq!(update.version.to_string(), "1.0.0");
    assert!(update.is_channel_switch);

    let staged = updater
        .download_and_stage(&update, |_| {})
        .await
        .expect("stage");
    assert_eq!(fixture.installed_version(), ALPHA);
    staged.install().expect("install");
    assert_eq!(fixture.installed_version(), "1.0.0");
}

#[tokio::test]
async fn a_downgrade_that_the_user_did_not_choose_is_never_offered() {
    for (running, channel, offered) in [
        ("1.0.1", UpdateChannel::Stable, "1.0.0"),
        (ALPHA, UpdateChannel::Alpha, "1.0.0"),
        (ALPHA, UpdateChannel::Stable, "1.0.1-alpha.149"),
        ("1.0.1", UpdateChannel::Alpha, "1.0.1-alpha.149"),
    ] {
        let fixture = Fixture::with_installed(running).await;
        let manifest = fixture.manifest(offered, b"older");
        fixture.serve_manifest(&manifest).await;
        fixture.serve_alpha_manifest(&manifest).await;
        let check = fixture.updater().check(channel).await.expect("check");
        assert_eq!(check, UpdateCheck::UpToDate, "{running} on {channel:?}");
    }
    let default_for = |version: &str| UpdateChannel::default_for(&version.parse().expect("semver"));
    assert_eq!(default_for("1.0.1"), UpdateChannel::Stable);
    assert_eq!(default_for(ALPHA), UpdateChannel::Alpha);
}

#[tokio::test]
async fn a_channel_switch_keeps_every_security_check() {
    let archive = release_archive("1.0.0");

    let fixture = Fixture::with_installed(ALPHA).await;
    let stranger = Fixture::new().await;
    fixture
        .serve_manifest(&stranger.manifest("1.0.0", &archive))
        .await;
    let check = fixture.updater().check(UpdateChannel::Stable).await;
    let error = check.expect_err("wrong key");
    assert!(matches!(error, UpdateError::SignatureMismatch), "{error}");

    let mut flipped = archive.clone();
    flipped[archive.len() / 2] ^= 1;
    let unsigned = |_: &Path| {};
    let other_app = |app: &Path| sign_app(app, "com.example.pigeon");
    let rejected = [
        ("hash", archive.clone(), flipped),
        ("size", archive.clone(), archive[1..].to_vec()),
        same_archive("codesign", archive_of("1.0.0", unsigned)),
        same_archive("identifier", archive_of("1.0.0", other_app)),
        same_archive("inner version", release_archive("0.9.0")),
    ];
    for (check, signed, served) in rejected {
        let fixture = Fixture::with_installed(ALPHA).await;
        fixture
            .serve_manifest(&fixture.manifest("1.0.0", &signed))
            .await;
        fixture.serve_archive(&served).await;
        let error = stage_error(&fixture).await;
        let is_expected = match check {
            "hash" => matches!(error, UpdateError::ChecksumMismatch),
            "size" => matches!(error, UpdateError::SizeMismatch { .. }),
            "codesign" => matches!(error, UpdateError::CodeSignature(_)),
            "identifier" => matches!(error, UpdateError::UntrustedIdentity(_)),
            _ => matches!(error, UpdateError::InvalidBundle(_)),
        };
        assert!(is_expected, "{check}: {error}");
        fixture.assert_untouched();
    }
}

fn same_archive(check: &'static str, archive: Vec<u8>) -> (&'static str, Vec<u8>, Vec<u8>) {
    (check, archive.clone(), archive)
}

fn archive_of(version: &str, prepare: impl FnOnce(&Path)) -> Vec<u8> {
    let folder = TempDir::new().expect("release folder");
    let app = build_app(folder.path(), version);
    prepare(&app);
    zip_app(&app)
}

const NEWER_SCHEMA: i32 = 4;

fn with_newer_mailbox(fixture: &Fixture) -> Updater {
    let config = UpdaterConfig {
        mailbox_schema_version: NEWER_SCHEMA,
        ..fixture.config()
    };
    Updater::new(config, fixture.bundle()).expect("updater")
}

#[tokio::test]
async fn a_stable_release_that_cannot_open_the_mailbox_is_not_offered() {
    let fixture = Fixture::with_installed(ALPHA).await;
    fixture
        .serve_manifest(&fixture.manifest("1.0.0", b"never downloaded"))
        .await;
    let check = with_newer_mailbox(&fixture)
        .check(UpdateChannel::Stable)
        .await;
    assert_eq!(
        check.expect("check"),
        UpdateCheck::IncompatibleMailbox(IncompatibleMailbox {
            version: "1.0.0".parse().expect("version"),
            supported: 3,
            found: NEWER_SCHEMA,
        })
    );
}

#[tokio::test]
async fn the_signed_app_and_not_the_manifest_decides_if_it_can_open_the_mailbox() {
    let fixture = Fixture::with_installed(ALPHA).await;
    let archive = release_archive("1.0.0");
    let mut manifest = fixture.manifest("1.0.0", &archive);
    manifest["max_schema_version"] = NEWER_SCHEMA.into();
    fixture.serve_manifest(&manifest).await;
    fixture.serve_archive(&archive).await;

    let updater = with_newer_mailbox(&fixture);
    let update = find_update(&updater).await;
    let error = updater
        .download_and_stage(&update, |_| {})
        .await
        .expect_err("the app inside supports schema 3");
    assert!(
        matches!(error, UpdateError::IncompatibleMailbox(_)),
        "{error}"
    );
    fixture.assert_untouched();
}

#[tokio::test]
async fn the_next_stable_release_that_opens_the_mailbox_installs() {
    let fixture = Fixture::with_installed(ALPHA).await;
    let archive = archive_of("1.0.1", |app| {
        set_max_schema_version(app, NEWER_SCHEMA);
        sign_app(app, BUNDLE_ID);
    });
    let mut manifest = fixture.manifest("1.0.1", &archive);
    manifest["max_schema_version"] = NEWER_SCHEMA.into();
    fixture.serve_manifest(&manifest).await;
    fixture.serve_archive(&archive).await;

    let updater = with_newer_mailbox(&fixture);
    let update = find_update(&updater).await;
    let staged = updater
        .download_and_stage(&update, |_| {})
        .await
        .expect("stage");
    staged.install().expect("install");
    assert_eq!(fixture.installed_version(), "1.0.1");
}

#[tokio::test]
async fn an_archive_that_was_pruned_after_the_check_is_reported_as_withdrawn() {
    let fixture = Fixture::new().await;
    fixture
        .serve_manifest(&fixture.manifest("1.1.0", b"pruned"))
        .await;
    let error = stage_error(&fixture).await;
    assert!(matches!(error, UpdateError::ArchiveWithdrawn), "{error}");
    fixture.assert_untouched();
}

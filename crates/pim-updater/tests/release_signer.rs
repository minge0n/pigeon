mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use pim_updater::{
    DEFAULT_UPDATER_PUBLIC_KEY, UpdateChannel, UpdateCheck, UpdateManifest, Updater, UpdaterConfig,
};
use semver::Version;
use support::Fixture;
use tempfile::TempDir;

const SIGNER: &str = env!("CARGO_BIN_EXE_pigeon-release-signer");

struct Release {
    folder: TempDir,
    key_file: PathBuf,
    public_key: String,
}

fn succeed(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("UTF-8")
}

fn fail(output: Output) -> String {
    assert!(!output.status.success(), "the command must fail");
    String::from_utf8(output.stderr).expect("UTF-8")
}

fn keygen(out: &Path) -> Output {
    Command::new(SIGNER)
        .args(["keygen", "--out"])
        .arg(out)
        .output()
        .expect("keygen")
}

impl Release {
    fn new() -> Self {
        let folder = TempDir::new().expect("folder");
        fs::write(folder.path().join("Pigeon.zip"), "archive").expect("archive");
        let key_file = folder.path().join("signing.key");
        succeed(keygen(&key_file));
        let public_key = succeed(
            Command::new(SIGNER)
                .args(["public-key", "--key"])
                .arg(&key_file)
                .output()
                .expect("public-key"),
        );
        Self {
            folder,
            key_file,
            public_key: public_key.trim().to_string(),
        }
    }

    fn sign(&self, version: &str, target: &str, extra: &[&str]) -> Output {
        Command::new(SIGNER)
            .current_dir(self.folder.path())
            .args(["sign", "--archive", "Pigeon.zip", "--key"])
            .arg(&self.key_file)
            .args(["--version", version, "--target", target])
            .args([
                "--url",
                &format!("https://example.com/{version}/{target}.zip"),
            ])
            .args(extra)
            .output()
            .expect("sign")
    }

    fn manifest(&self) -> UpdateManifest {
        let json = fs::read(self.folder.path().join("latest.json")).expect("latest.json");
        UpdateManifest::parse(&json).expect("manifest")
    }
}

#[test]
fn keygen_protects_the_private_key_and_never_replaces_one() {
    let release = Release::new();
    let mode = fs::metadata(&release.key_file)
        .expect("key file")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    let key = fs::read(&release.key_file).expect("key");
    fail(keygen(&release.key_file));
    assert_eq!(fs::read(&release.key_file).expect("key"), key);
}

#[tokio::test]
async fn a_signed_manifest_is_offered_by_the_updater() {
    let release = Release::new();
    let notes = release.folder.path().join("notes.md");
    fs::write(&notes, "Faster sync.\n").expect("notes");
    for target in ["macos-aarch64", "macos-x86_64"] {
        succeed(release.sign(
            "1.1.0",
            target,
            &[
                "--notes-file",
                "notes.md",
                "--min-macos-version",
                "14.0",
                "--max-schema-version",
                "4",
                "--public-key",
                &release.public_key,
            ],
        ));
    }
    let manifest = release.manifest();
    assert_eq!(manifest.artifacts.len(), 2, "targets are merged");
    assert_eq!(manifest.max_schema_version, 4);

    let fixture = Fixture::new().await;
    fixture
        .serve_manifest(&serde_json::to_value(&manifest).expect("json"))
        .await;
    let config = UpdaterConfig {
        public_key: release.public_key.parse().expect("public key"),
        ..fixture.config()
    };
    let updater = Updater::new(config, fixture.bundle()).expect("updater");
    let UpdateCheck::Available(update) = updater.check(UpdateChannel::Stable).await.expect("check")
    else {
        panic!("the release must be offered");
    };
    assert_eq!(update.version.to_string(), "1.1.0");
    assert_eq!(update.notes, "Faster sync.");
}

/// The fixture was signed once with the production key. Version 0.0.0 is older than every release,
/// so no installed app can be offered it. When this fails, the public key in the source no longer
/// belongs to the private key, and installed apps would refuse every later release.
#[tokio::test]
async fn the_default_public_key_accepts_releases_signed_with_the_production_key() {
    let fixture = Fixture::new().await;
    let manifest = serde_json::from_str(include_str!("fixtures/production-key-latest.json"))
        .expect("manifest");
    fixture.serve_manifest(&manifest).await;
    let config = UpdaterConfig {
        public_key: DEFAULT_UPDATER_PUBLIC_KEY.parse().expect("public key"),
        current_version: "0.0.0-alpha".parse().expect("version"),
        ..fixture.config()
    };
    let updater = Updater::new(config, fixture.bundle()).expect("updater");
    let check = updater
        .check(UpdateChannel::Stable)
        .await
        .expect("signed by the production key");
    assert!(matches!(check, UpdateCheck::Available(_)), "{check:?}");
}

#[test]
fn a_private_key_for_another_app_is_reported_before_a_release_is_built() {
    let release = Release::new();
    let expect = |public_key: &str| {
        Command::new(SIGNER)
            .args(["public-key", "--key"])
            .arg(&release.key_file)
            .args(["--expect", public_key])
            .output()
            .expect("public-key")
    };
    succeed(expect(&release.public_key));
    let error = fail(expect(DEFAULT_UPDATER_PUBLIC_KEY));
    assert!(error.contains("does not belong"), "{error}");
}

#[test]
fn a_new_version_starts_a_new_manifest_and_an_older_one_is_refused() {
    let release = Release::new();
    succeed(release.sign("1.1.0", "macos-x86_64", &["--notes", "First"]));
    succeed(release.sign("1.2.0", "macos-aarch64", &[]));
    let manifest = release.manifest();
    assert_eq!(manifest.version.to_string(), "1.2.0");
    assert_eq!(manifest.notes, "");
    assert_eq!(
        manifest.artifacts.keys().collect::<Vec<_>>(),
        ["macos-aarch64"]
    );

    fail(release.sign("1.1.0", "macos-aarch64", &[]));
    assert_eq!(release.manifest(), manifest);
}

#[test]
fn unsafe_signing_requests_are_refused() {
    let release = Release::new();
    let other = Release::new();
    fail(release.sign(
        "1.1.0",
        "macos-aarch64",
        &["--public-key", &other.public_key],
    ));
    fail(release.sign("1.1.0", "macos-arm", &[]));
    fail(
        Command::new(SIGNER)
            .current_dir(release.folder.path())
            .args(["sign", "--archive", "Pigeon.zip", "--key", "signing.key"])
            .args(["--version", "1.1.0", "--target", "macos-aarch64"])
            .args(["--url", "http://example.com/Pigeon.zip"])
            .output()
            .expect("sign"),
    );
    fs::set_permissions(&release.key_file, fs::Permissions::from_mode(0o644)).expect("chmod");
    let error = fail(release.sign("1.1.0", "macos-aarch64", &[]));
    assert!(error.contains("chmod 600"), "{error}");
    assert!(!release.folder.path().join("latest.json").exists());
}

#[test]
fn ci_can_pass_the_key_in_the_environment() {
    let release = Release::new();
    let output = Command::new(SIGNER)
        .arg("public-key")
        .env(
            "PIGEON_UPDATER_SIGNING_KEY",
            fs::read_to_string(&release.key_file).expect("key"),
        )
        .output()
        .expect("public-key");
    assert_eq!(succeed(output).trim(), release.public_key);
}

const RELEASE_VERSION: &str = include_str!("../../../scripts/release-version.sh");
const PACKAGE_UPDATE_RELEASE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/package-update-release.sh"
);
const NOTARIZE_MACOS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/notarize-macos.sh"
);
const PUBLISH_ALPHA: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/publish-alpha-release.sh"
);
const RELEASE_WORKFLOW: &str = include_str!("../../../.github/workflows/release.yml");

/// A repository whose only package is an empty `gpui-mail`, with the real version script.
struct VersionedRepository {
    folder: TempDir,
}

impl VersionedRepository {
    fn new(version: &str) -> Self {
        let folder = TempDir::new().expect("folder");
        let root = folder.path();
        fs::create_dir(root.join("scripts")).expect("scripts");
        fs::create_dir(root.join("src")).expect("src");
        fs::write(root.join("src/lib.rs"), "").expect("lib.rs");
        fs::write(root.join("scripts/release-version.sh"), RELEASE_VERSION).expect("script");
        let repository = Self { folder };
        repository.git(&["init", "--quiet"]);
        repository.commit_version(version);
        repository
    }

    fn git(&self, args: &[&str]) {
        succeed(
            Command::new("git")
                .current_dir(self.folder.path())
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .expect("git"),
        );
    }

    fn commit_version(&self, version: &str) {
        let package = format!("name = \"gpui-mail\"\nversion = \"{version}\"\n");
        for (file, content) in [
            ("Cargo.toml", format!("[package]\n{package}")),
            (
                "Cargo.lock",
                format!("version = 4\n\n[[package]]\n{package}"),
            ),
        ] {
            fs::write(self.folder.path().join(file), content).expect(file);
        }
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "--allow-empty", "--message", version]);
    }

    fn version(&self, channel: &str) -> Output {
        version_in(self.folder.path(), channel)
    }
}

fn version_in(root: &Path, channel: &str) -> Output {
    Command::new("bash")
        .arg(root.join("scripts/release-version.sh"))
        .arg(channel)
        .output()
        .expect("release-version.sh")
}

#[test]
fn each_commit_gives_an_alpha_between_the_last_stable_release_and_the_next() {
    let repository = VersionedRepository::new("1.0.9");
    let version = |channel| -> Version {
        succeed(repository.version(channel))
            .trim()
            .parse()
            .expect("semver")
    };
    let stable = version("stable");
    assert_eq!(stable.to_string(), "1.0.9");
    for _ in 1..9 {
        repository.commit_version("1.0.9");
    }
    let ninth = version("alpha");
    assert_eq!(ninth.to_string(), "1.0.10-alpha.9");
    repository.commit_version("1.0.9");
    let tenth = version("alpha");
    assert_eq!(tenth.to_string(), "1.0.10-alpha.10");
    repository.commit_version("1.0.10");
    let next_stable = version("stable");
    assert!(stable < ninth && ninth < tenth && tenth < next_stable);
}

#[test]
fn an_alpha_version_is_refused_when_its_commit_count_or_base_is_wrong() {
    let repository = VersionedRepository::new("1.0.0");
    repository.commit_version("1.0.0");
    let clones = TempDir::new().expect("folder");
    let shallow = clones.path().join("shallow");
    succeed(
        Command::new("git")
            .args(["clone", "--quiet", "--depth", "1"])
            .arg(format!("file://{}", repository.folder.path().display()))
            .arg(&shallow)
            .output()
            .expect("git clone"),
    );
    let error = fail(version_in(&shallow, "alpha"));
    assert!(error.contains("shallow"), "{error}");

    repository.commit_version("1.1.0-beta.1");
    fail(repository.version("alpha"));
    fail(repository.version("nightly"));
}

/// Stands in for the GitHub CLI. The assets of the alpha release are the files in `$STATE/assets`.
const GH: &str = r#"#!/bin/sh
echo "$*" >> "$STATE/calls"
case "$*" in
"api repos/owner/pigeon/releases/tags/alpha --jq .id")
    if [ -f "$STATE/lookup-error" ]; then cat "$STATE/lookup-error" >&2; exit 1; fi
    if [ ! -d "$STATE/assets" ]; then echo "gh: Not Found (HTTP 404)" >&2; exit 1; fi
    echo 7
    ;;
"api --paginate repos/owner/pigeon/releases/7/assets --jq .[].name") ls "$STATE/assets" ;;
"release create alpha --prerelease "*) mkdir "$STATE/assets" ;;
"release download alpha --pattern latest.json --dir "*) cp "$STATE/assets/latest.json" "$7" ;;
"release upload alpha "*" --clobber")
    shift 3
    while [ "$#" -gt 1 ]; do
        cp "$1" "$STATE/assets/"
        shift
    done
    ;;
"release delete-asset alpha "*" --yes") rm "$STATE/assets/$4" ;;
"api --method PATCH repos/owner/pigeon/git/refs/tags/alpha "*) ;;
"release edit alpha --prerelease "*) ;;
*) echo "unexpected: gh $*" >&2; exit 64 ;;
esac
"#;

/// The `alpha` prerelease on GitHub, before and after a run of `publish-alpha-release.sh`.
struct AlphaRelease {
    state: TempDir,
}

impl AlphaRelease {
    fn missing() -> Self {
        let state = TempDir::new().expect("folder");
        let gh = state.path().join("gh");
        fs::write(&gh, GH).expect("gh");
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).expect("chmod");
        Self { state }
    }

    fn with_manifest(manifest: &str) -> Self {
        let release = Self::missing();
        let assets = release.state.path().join("assets");
        fs::create_dir(&assets).expect("assets");
        fs::write(assets.join("latest.json"), manifest).expect("latest.json");
        release
    }

    fn with_version(version: &str) -> Self {
        let manifest = format!(
            r#"{{"version":"{version}","pub_date":"2026-12-24T09:00:00Z","artifacts":{{}}}}"#
        );
        let release = Self::with_manifest(&manifest);
        let archive = format!("assets/Pigeon-{version}-macos-aarch64.zip");
        let dmg = format!("assets/Pigeon-{version}-macos-aarch64.dmg");
        fs::write(release.state.path().join(archive), "published").expect("archive");
        fs::write(release.state.path().join(dmg), "published-dmg").expect("dmg");
        release
    }

    fn publish(&self, version: &str) -> Output {
        let build = Release::new();
        succeed(build.sign(version, "macos-aarch64", &[]));
        let archive = format!("Pigeon-{version}-macos-aarch64.zip");
        let dmg = format!("Pigeon-{version}-macos-aarch64.dmg");
        fs::rename(
            build.folder.path().join("Pigeon.zip"),
            build.folder.path().join(archive),
        )
        .expect("rename");
        fs::write(build.folder.path().join(dmg), "installer-dmg").expect("dmg");
        let path = std::env::var("PATH").expect("PATH");
        Command::new("bash")
            .arg(PUBLISH_ALPHA)
            .env("PATH", format!("{}:{path}", self.state.path().display()))
            .env("STATE", self.state.path())
            .env("GH_REPO", "owner/pigeon")
            .env("PIGEON_RELEASE_COMMIT", "abc")
            .env("PIGEON_UPDATE_DIR", build.folder.path())
            .env("PIGEON_RELEASE_SIGNER", SIGNER)
            .output()
            .expect("publish-alpha-release.sh")
    }

    fn assets(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.state.path().join("assets"))
            .expect("assets")
            .map(|entry| entry.expect("entry").file_name())
            .map(|name| name.into_string().expect("UTF-8"))
            .collect();
        names.sort();
        names
    }

    fn manifest(&self) -> String {
        fs::read_to_string(self.state.path().join("assets/latest.json")).expect("latest.json")
    }

    /// The calls that change the release, in order.
    fn changes(&self) -> Vec<String> {
        let calls = fs::read_to_string(self.state.path().join("calls")).unwrap_or_default();
        calls
            .lines()
            .filter(|call| {
                call.contains("PATCH")
                    || (call.starts_with("release") && !call.starts_with("release download"))
            })
            .map(str::to_string)
            .collect()
    }
}

#[test]
fn a_newer_alpha_replaces_the_published_one_and_its_archive() {
    let published = AlphaRelease::with_version("1.0.1-alpha.99");
    succeed(published.publish("1.0.1-alpha.100"));

    assert_eq!(
        published.assets(),
        [
            "Pigeon-1.0.1-alpha.100-macos-aarch64.dmg",
            "Pigeon-1.0.1-alpha.100-macos-aarch64.zip",
            "latest.json"
        ]
    );
    assert!(published.manifest().contains("1.0.1-alpha.100"));
    let changes = published.changes();
    let position = |part: &str| {
        changes
            .iter()
            .position(|change| change.contains(part))
            .unwrap_or_else(|| panic!("no {part} in {changes:?}"))
    };
    let installer_and_archive = position("alpha.100-macos-aarch64.dmg");
    let manifest = position("latest.json --clobber");
    let prune_dmg = position("delete-asset alpha Pigeon-1.0.1-alpha.99-macos-aarch64.dmg");
    let prune_zip = position("delete-asset alpha Pigeon-1.0.1-alpha.99-macos-aarch64.zip");
    assert!(
        installer_and_archive < manifest && manifest < prune_dmg && manifest < prune_zip,
        "{changes:?}"
    );
    assert!(changes[position("PATCH")].contains("sha=abc"));
}

#[test]
fn the_first_alpha_creates_the_prerelease() {
    let release = AlphaRelease::missing();
    succeed(release.publish("1.0.1-alpha.1"));
    assert_eq!(
        release.assets(),
        [
            "Pigeon-1.0.1-alpha.1-macos-aarch64.dmg",
            "Pigeon-1.0.1-alpha.1-macos-aarch64.zip",
            "latest.json"
        ]
    );
}

#[test]
fn an_alpha_that_is_not_newer_than_the_published_one_changes_nothing() {
    for version in ["1.0.1-alpha.100", "1.0.1-alpha.99"] {
        let published = AlphaRelease::with_version("1.0.1-alpha.100");
        let manifest = published.manifest();
        let output = succeed(published.publish(version));
        assert!(output.contains("Nothing was published"), "{output}");
        assert_eq!(published.changes(), [""; 0], "{version}");
        assert_eq!(published.manifest(), manifest);
    }
}

#[test]
fn an_alpha_is_not_published_while_the_published_version_is_unknown() {
    let garbled = AlphaRelease::with_manifest("{");
    fail(garbled.publish("1.0.1-alpha.100"));
    assert_eq!(garbled.changes(), [""; 0]);

    let unreachable = AlphaRelease::with_version("1.0.1-alpha.101");
    fs::write(
        unreachable.state.path().join("lookup-error"),
        "gh: Server Error (HTTP 502)",
    )
    .expect("lookup error");
    fail(unreachable.publish("1.0.1-alpha.100"));
    assert_eq!(unreachable.changes(), [""; 0]);
}

#[test]
fn a_stable_version_never_reaches_the_alpha_release() {
    let published = AlphaRelease::with_version("1.0.1-alpha.100");
    fail(published.publish("1.0.1"));
    assert_eq!(published.changes(), [""; 0]);
}

#[cfg(target_os = "macos")]
#[test]
fn package_update_release_produces_headless_udzo_dmg_alongside_zip_and_manifest() {
    let release = Release::new();
    let version = "1.0.1-alpha.200";
    let target = if cfg!(target_arch = "aarch64") {
        "macos-aarch64"
    } else {
        "macos-x86_64"
    };

    let app = release.folder.path().join("Pigeon.app");
    let macos_dir = app.join("Contents/MacOS");
    fs::create_dir_all(&macos_dir).expect("app dirs");
    fs::write(macos_dir.join("pigeon"), "#!/bin/sh\necho Pigeon\n").expect("binary");
    fs::set_permissions(macos_dir.join("pigeon"), fs::Permissions::from_mode(0o755))
        .expect("chmod");
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>me.mingeon.pigeon</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>{version}</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>PigeonMaxSchemaVersion</key><integer>4</integer>
  <key>PigeonUpdaterPublicKey</key><string>{}</string>
</dict>
</plist>
"#,
        release.public_key
    );
    fs::write(app.join("Contents/Info.plist"), plist).expect("plist");

    let update_dir = release.folder.path().join("out");
    let output = Command::new("bash")
        .arg(PACKAGE_UPDATE_RELEASE)
        .env("PIGEON_APP_BUNDLE", &app)
        .env("PIGEON_RELEASE_SIGNER", SIGNER)
        .env("PIGEON_UPDATE_DIR", &update_dir)
        .env("PIGEON_UPDATER_SIGNING_KEY_FILE", &release.key_file)
        .env("PIGEON_UPDATER_PUBKEY", &release.public_key)
        .env("PIGEON_CODESIGN_IDENTITY", "-")
        .env("PIGEON_RELEASE_CHANNEL", "alpha")
        .env_remove("APPLE_NOTARY_KEY_P8")
        .env_remove("APPLE_NOTARY_KEY_PATH")
        .env_remove("APPLE_NOTARY_KEY_ID")
        .env_remove("APPLE_NOTARY_ISSUER_ID")
        .env_remove("APPLE_ID")
        .env_remove("APPLE_TEAM_ID")
        .env_remove("APPLE_APP_SPECIFIC_PASSWORD")
        .output()
        .expect("package-update-release.sh");
    succeed(output);

    let dmg = update_dir.join(format!("Pigeon-{version}-{target}.dmg"));
    let zip = update_dir.join(format!("Pigeon-{version}-{target}.zip"));
    let manifest_path = update_dir.join("latest.json");

    assert!(fs::metadata(&dmg).expect("dmg").len() > 0);
    assert!(fs::metadata(&zip).expect("zip").len() > 0);

    let info = succeed(
        Command::new("hdiutil")
            .args(["imageinfo"])
            .arg(&dmg)
            .output()
            .expect("hdiutil imageinfo"),
    );
    assert!(info.contains("Format: UDZO"), "{info}");

    let manifest =
        UpdateManifest::parse(&fs::read(&manifest_path).expect("latest.json")).expect("manifest");
    assert_eq!(manifest.version.to_string(), version);
    let artifact = manifest.artifacts.get(target).expect("target artifact");
    assert!(
        artifact
            .url
            .ends_with(&format!("/Pigeon-{version}-{target}.zip")),
        "manifest url must point to .zip, got {}",
        artifact.url
    );
}

#[test]
fn notarize_helper_supports_app_store_connect_api_key_and_apple_id_fallback() {
    let dir = TempDir::new().expect("dir");
    let xcrun = dir.path().join("xcrun");
    let stub = r#"#!/bin/sh
echo "$*" >> "$STATE/xcrun-calls"
prev=""
for arg in "$@"; do
    if [ "$prev" = "--key" ]; then
        echo "$arg" > "$STATE/key-path"
        stat -f '%Lp' "$arg" > "$STATE/key-mode"
        cat "$arg" > "$STATE/key-content"
    fi
    prev="$arg"
done
"#;
    fs::write(&xcrun, stub).expect("xcrun");
    fs::set_permissions(&xcrun, fs::Permissions::from_mode(0o755)).expect("chmod");

    let artifact = dir.path().join("Pigeon.dmg");
    fs::write(&artifact, "dmg").expect("artifact");
    let path = std::env::var("PATH").expect("PATH");
    let stub_path = format!("{}:{path}", dir.path().display());

    let run = |args: &[&str], envs: &[(&str, &str)]| {
        let mut cmd = Command::new("bash");
        cmd.arg(NOTARIZE_MACOS)
            .args(args)
            .env("PATH", &stub_path)
            .env("STATE", dir.path())
            .env_remove("APPLE_NOTARY_KEY_P8")
            .env_remove("APPLE_NOTARY_KEY_PATH")
            .env_remove("APPLE_NOTARY_KEY_ID")
            .env_remove("APPLE_NOTARY_ISSUER_ID")
            .env_remove("APPLE_ID")
            .env_remove("APPLE_TEAM_ID")
            .env_remove("APPLE_APP_SPECIFIC_PASSWORD");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().expect("notarize-macos.sh")
    };

    fail(run(&["--check"], &[]));

    let pem = [
        "-----",
        "BEGIN ",
        "PRIVATE KEY-----\nTESTKEYDATA\n-----",
        "END ",
        "PRIVATE KEY-----",
    ]
    .concat();
    let api_key_envs = [
        ("APPLE_NOTARY_KEY_P8", pem.as_str()),
        ("APPLE_NOTARY_KEY_ID", "test-key-id"),
        (
            "APPLE_NOTARY_ISSUER_ID",
            "00000000-0000-0000-0000-000000000000",
        ),
    ];
    assert_eq!(
        succeed(run(&["--check"], &api_key_envs)).trim(),
        "api-key-p8"
    );
    succeed(run(
        &["submit", artifact.to_str().expect("utf8")],
        &api_key_envs,
    ));

    let temp_key_path = fs::read_to_string(dir.path().join("key-path"))
        .expect("key-path")
        .trim()
        .to_string();
    assert!(temp_key_path.ends_with("AuthKey_test-key-id.p8"));
    assert_eq!(
        fs::read_to_string(dir.path().join("key-mode"))
            .expect("key-mode")
            .trim(),
        "600"
    );
    assert!(
        fs::read_to_string(dir.path().join("key-content"))
            .expect("key-content")
            .contains("TESTKEYDATA")
    );
    assert!(
        !Path::new(&temp_key_path).exists(),
        "temporary .p8 key file must be removed after submit"
    );

    let key_file = dir.path().join("AuthKey_FILE999.p8");
    fs::write(&key_file, pem).expect("key file");
    let key_path_envs = [
        ("APPLE_NOTARY_KEY_PATH", key_file.to_str().expect("utf8")),
        ("APPLE_NOTARY_KEY_ID", "FILE999"),
        (
            "APPLE_NOTARY_ISSUER_ID",
            "00000000-0000-0000-0000-000000000000",
        ),
    ];
    assert_eq!(
        succeed(run(&["--check"], &key_path_envs)).trim(),
        "api-key-path"
    );
    succeed(run(
        &["submit", artifact.to_str().expect("utf8")],
        &key_path_envs,
    ));

    let apple_id_envs = [
        ("APPLE_ID", "dev@example.com"),
        ("APPLE_TEAM_ID", "test-team"),
        ("APPLE_APP_SPECIFIC_PASSWORD", "abcd-efgh"),
    ];
    assert_eq!(
        succeed(run(&["--check"], &apple_id_envs)).trim(),
        "apple-id"
    );
    succeed(run(
        &["submit", artifact.to_str().expect("utf8")],
        &apple_id_envs,
    ));

    let calls = fs::read_to_string(dir.path().join("xcrun-calls")).expect("xcrun-calls");
    let lines: Vec<_> = calls.lines().collect();
    assert_eq!(lines.len(), 3, "{calls}");
    assert!(
        lines[0]
            .contains("--key-id test-key-id --issuer 00000000-0000-0000-0000-000000000000 --wait")
    );
    assert!(
        lines[1].contains("--key-id FILE999 --issuer 00000000-0000-0000-0000-000000000000 --wait")
    );
    assert!(
        lines[2]
            .contains("--apple-id dev@example.com --team-id test-team --password abcd-efgh --wait")
    );
}

#[test]
fn alpha_secrets_gate_accepts_app_store_connect_api_key_and_apple_id() {
    let start = RELEASE_WORKFLOW
        .find("missing=()\n")
        .expect("secrets_check script");
    let tail = &RELEASE_WORKFLOW[start..];
    let end = tail
        .find("\n      - uses: actions/checkout@")
        .expect("end of secrets_check step");
    let script: String = tail[..end]
        .lines()
        .map(|line| line.strip_prefix("          ").unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n");

    let run_gate = |channel: &str, envs: &[(&str, &str)]| -> String {
        let dir = TempDir::new().expect("dir");
        let output_file = dir.path().join("github_output");
        let summary_file = dir.path().join("github_summary");
        let mut cmd = Command::new("bash");
        cmd.args(["-euo", "pipefail", "-c", &script])
            .env("GITHUB_OUTPUT", &output_file)
            .env("GITHUB_STEP_SUMMARY", &summary_file)
            .env("PIGEON_RELEASE_CHANNEL", channel)
            .env("APPLE_CERTIFICATE_P12_BASE64", "")
            .env("APPLE_CERTIFICATE_PASSWORD", "")
            .env("PIGEON_CODESIGN_IDENTITY", "")
            .env("APPLE_NOTARY_KEY_P8", "")
            .env("APPLE_NOTARY_KEY_ID", "")
            .env("APPLE_NOTARY_ISSUER_ID", "")
            .env("APPLE_ID", "")
            .env("APPLE_TEAM_ID", "")
            .env("APPLE_APP_SPECIFIC_PASSWORD", "")
            .env("PIGEON_UPDATER_SIGNING_KEY", "");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        succeed(cmd.output().expect("secrets_check"));
        fs::read_to_string(&output_file).expect("github_output")
    };

    let base = [
        ("APPLE_CERTIFICATE_P12_BASE64", "p12"),
        ("APPLE_CERTIFICATE_PASSWORD", "pw"),
        ("PIGEON_CODESIGN_IDENTITY", "Developer ID Application: Test"),
        ("PIGEON_UPDATER_SIGNING_KEY", "ed25519"),
    ];

    let mut api_key = base.to_vec();
    api_key.extend([
        ("APPLE_NOTARY_KEY_P8", "pem"),
        ("APPLE_NOTARY_KEY_ID", "KEY123"),
        ("APPLE_NOTARY_ISSUER_ID", "ISSUER123"),
    ]);
    let api_key_out = run_gate("alpha", &api_key);
    assert!(
        api_key_out.lines().any(|l| l == "are-set=true"),
        "{api_key_out}"
    );
    assert!(
        api_key_out.lines().any(|l| l == "proceed=true"),
        "{api_key_out}"
    );

    let mut apple_id = base.to_vec();
    apple_id.extend([
        ("APPLE_ID", "dev@example.com"),
        ("APPLE_TEAM_ID", "test-team"),
        ("APPLE_APP_SPECIFIC_PASSWORD", "app-pw"),
    ]);
    let apple_id_out = run_gate("alpha", &apple_id);
    assert!(
        apple_id_out.lines().any(|l| l == "are-set=true"),
        "{apple_id_out}"
    );
    assert!(
        apple_id_out.lines().any(|l| l == "proceed=true"),
        "{apple_id_out}"
    );

    let missing_notary_alpha = run_gate("alpha", &base);
    assert!(
        missing_notary_alpha.lines().any(|l| l == "are-set=false"),
        "{missing_notary_alpha}"
    );
    assert!(
        missing_notary_alpha.lines().any(|l| l == "proceed=false"),
        "{missing_notary_alpha}"
    );

    let missing_all_stable = run_gate("stable", &[]);
    assert!(
        missing_all_stable.lines().any(|l| l == "proceed=false"),
        "{missing_all_stable}"
    );

    let updater_only_stable = run_gate("stable", &[("PIGEON_UPDATER_SIGNING_KEY", "ed25519")]);
    assert!(
        updater_only_stable.lines().any(|l| l == "are-set=false"),
        "{updater_only_stable}"
    );
    assert!(
        updater_only_stable.lines().any(|l| l == "proceed=true"),
        "{updater_only_stable}"
    );
}

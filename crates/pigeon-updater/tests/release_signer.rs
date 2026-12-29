#![cfg(unix)]

#[cfg(target_os = "macos")]
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use pigeon_updater::{
    DEFAULT_UPDATER_PUBLIC_KEY, UpdateManifest, format_embedded_release_metadata,
};
#[cfg(target_os = "macos")]
use pigeon_updater::{
    UpdateChannel, UpdateCheck, UpdatePublicKey, UpdateTarget, Updater, UpdaterConfig,
    schema_signing_payload, signing_payload,
};
use semver::Version;
#[cfg(target_os = "macos")]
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

#[cfg(target_os = "macos")]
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

#[test]
fn signer_merges_macos_windows_and_linux_targets_into_one_manifest() {
    let release = Release::new();
    for target in ["macos-aarch64", "windows-x86_64", "linux-x86_64"] {
        succeed(release.sign(
            "0.3.0",
            target,
            &[
                "--max-schema-version",
                "5",
                "--public-key",
                &release.public_key,
            ],
        ));
    }
    let manifest = release.manifest();
    assert_eq!(manifest.version.to_string(), "0.3.0");
    assert_eq!(manifest.max_schema_version, 5);
    assert_eq!(manifest.artifacts.len(), 3);
    for target in ["macos-aarch64", "windows-x86_64", "linux-x86_64"] {
        let artifact = manifest.artifacts.get(target).expect(target);
        assert_eq!(artifact.max_schema_version, Some(5));
        assert!(artifact.max_schema_signature.is_some());
    }
}

/// The fixture was signed once with the production key. Version 0.0.0 is older than every release,
/// so no installed app can be offered it. When this fails, the public key in the source no longer
/// belongs to the private key, and installed apps would refuse every later release.
#[cfg(target_os = "macos")]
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
#[cfg(target_os = "macos")]
const PACKAGE_MACOS_DMG: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/package-macos-dmg.sh"
);
#[cfg(target_os = "macos")]
const PACKAGE_UPDATE_RELEASE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/package-update-release.sh"
);
#[cfg(target_os = "macos")]
const NOTARIZE_MACOS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/notarize-macos.sh"
);
const PACKAGE_LINUX_RELEASE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/package-linux-release.sh"
);
const PACKAGE_WINDOWS_RELEASE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/package-windows-release.sh"
);
const PUBLISH_ALPHA: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/publish-alpha-release.sh"
);
const GENERATE_RELEASE_NOTES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/generate-release-notes.sh"
);
const RELEASE_WORKFLOW: &str = include_str!("../../../.github/workflows/release.yml");

/// A repository whose only package is an empty `pigeon`, with the real version script.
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
        let package = format!("name = \"pigeon\"\nversion = \"{version}\"\n");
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

/// Stands in for the GitHub CLI. Each release tag keeps its assets under `$STATE/releases/<tag>/assets`.
const GH: &str = r#"#!/bin/sh
echo "$*" >> "$STATE/calls"
case "$1" in
api)
    shift
    if [ "$1" = "--paginate" ]; then
        shift
        case "$1" in
        repos/owner/pigeon/releases/*/assets)
            rel_id="${1#repos/owner/pigeon/releases/}"
            rel_id="${rel_id%/assets}"
            tag="$(cat "$STATE/id-$rel_id")"
            ls "$STATE/releases/$tag/assets"
            ;;
        *) echo "unexpected: gh api --paginate $*" >&2; exit 64 ;;
        esac
    elif [ "$1" = "--method" ] && [ "$2" = "PATCH" ]; then
        shift 2
        case "$1" in
        repos/owner/pigeon/git/refs/tags/alpha) ;;
        *) echo "unexpected: gh api --method PATCH $*" >&2; exit 64 ;;
        esac
    else
        case "$1" in
        repos/owner/pigeon/releases/tags/*)
            tag="${1#repos/owner/pigeon/releases/tags/}"
            if [ "$tag" = "alpha" ] && [ -f "$STATE/lookup-error" ]; then
                cat "$STATE/lookup-error" >&2
                exit 1
            fi
            if [ ! -d "$STATE/releases/$tag/assets" ]; then
                echo "gh: Not Found (HTTP 404)" >&2
                exit 1
            fi
            cat "$STATE/releases/$tag/id"
            ;;
        *) echo "unexpected: gh api $*" >&2; exit 64 ;;
        esac
    fi
    ;;
release)
    shift
    subcmd="$1"
    shift
    case "$subcmd" in
    create)
        tag="$1"
        shift
        mkdir -p "$STATE/releases/$tag/assets"
        next_id=1
        if [ -f "$STATE/next-id" ]; then
            next_id="$(cat "$STATE/next-id")"
        fi
        echo "$next_id" > "$STATE/releases/$tag/id"
        echo "$tag" > "$STATE/id-$next_id"
        echo $((next_id + 1)) > "$STATE/next-id"
        while [ "$#" -gt 0 ]; do
            case "$1" in
            --title) echo "$2" > "$STATE/releases/$tag/title"; shift 2 ;;
            --notes-file) cp "$2" "$STATE/releases/$tag/notes"; shift 2 ;;
            --notes) printf '%s' "$2" > "$STATE/releases/$tag/notes"; shift 2 ;;
            --target) echo "$2" > "$STATE/releases/$tag/target"; shift 2 ;;
            --prerelease|--draft) shift ;;
            *)
                if [ -f "$1" ]; then
                    cp "$1" "$STATE/releases/$tag/assets/"
                fi
                shift
                ;;
            esac
        done
        ;;
    delete-asset)
        tag="$1"
        asset="$2"
        rm -f "$STATE/releases/$tag/assets/$asset"
        ;;
    edit)
        tag="$1"
        shift
        while [ "$#" -gt 0 ]; do
            case "$1" in
            --title) echo "$2" > "$STATE/releases/$tag/title"; shift 2 ;;
            --notes-file) cp "$2" "$STATE/releases/$tag/notes"; shift 2 ;;
            --notes) printf '%s' "$2" > "$STATE/releases/$tag/notes"; shift 2 ;;
            --prerelease) shift ;;
            *) shift ;;
            esac
        done
        ;;
    download)
        tag="$1"
        shift
        pattern=""
        dir=""
        while [ "$#" -gt 0 ]; do
            case "$1" in
            --pattern) pattern="$2"; shift 2 ;;
            --dir) dir="$2"; shift 2 ;;
            *) shift ;;
            esac
        done
        cp "$STATE/releases/$tag/assets/$pattern" "$dir/"
        ;;
    upload)
        tag="$1"
        shift
        while [ "$#" -gt 0 ]; do
            if [ "$1" = "--clobber" ]; then
                shift
                continue
            fi
            cp "$1" "$STATE/releases/$tag/assets/"
            shift
        done
        ;;
    *) echo "unexpected: gh release $subcmd $*" >&2; exit 64 ;;
    esac
    ;;
*) echo "unexpected: gh $*" >&2; exit 64 ;;
esac
"#;

/// GitHub releases state before and after a run of `publish-alpha-release.sh`.
struct AlphaRelease {
    state: TempDir,
}

impl AlphaRelease {
    fn missing() -> Self {
        let state = TempDir::new().expect("folder");
        let gh = state.path().join("gh");
        fs::write(&gh, GH).expect("gh");
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).expect("chmod");
        fs::write(state.path().join("next-id"), "10\n").expect("next-id");
        Self { state }
    }

    fn seed_release(&self, tag: &str, id: &str) -> PathBuf {
        let dir = self.state.path().join("releases").join(tag);
        let assets = dir.join("assets");
        fs::create_dir_all(&assets).expect("assets");
        fs::write(dir.join("id"), format!("{id}\n")).expect("id");
        fs::write(
            self.state.path().join(format!("id-{id}")),
            format!("{tag}\n"),
        )
        .expect("id map");
        assets
    }

    fn with_manifest(manifest: &str) -> Self {
        let release = Self::missing();
        let assets = release.seed_release("alpha", "7");
        fs::write(assets.join("latest.json"), manifest).expect("latest.json");
        release
    }

    fn with_version(version: &str) -> Self {
        let manifest = format!(
            r#"{{"version":"{version}","pub_date":"2026-12-24T09:00:00Z","artifacts":{{}}}}"#
        );
        let release = Self::with_manifest(&manifest);
        let version_assets = release.seed_release(&format!("alpha-{version}"), "8");
        let archive = format!("Pigeon-{version}-macos-aarch64.zip");
        let dmg = format!("Pigeon-{version}-macos-aarch64.dmg");
        fs::write(version_assets.join(archive), "published").expect("archive");
        fs::write(version_assets.join(dmg), "published-dmg").expect("dmg");
        release
    }

    fn publish(&self, version: &str) -> Output {
        self.publish_with_notes(version, None)
    }

    fn publish_with_notes(&self, version: &str, notes: Option<&str>) -> Output {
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
        let mut cmd = Command::new("bash");
        cmd.arg(PUBLISH_ALPHA)
            .env("PATH", format!("{}:{path}", self.state.path().display()))
            .env("STATE", self.state.path())
            .env("GH_REPO", "owner/pigeon")
            .env("PIGEON_RELEASE_COMMIT", "abc")
            .env("PIGEON_UPDATE_DIR", build.folder.path())
            .env("PIGEON_RELEASE_SIGNER", SIGNER);
        if let Some(body) = notes {
            let notes_file = build.folder.path().join("notes.md");
            fs::write(&notes_file, body).expect("notes");
            cmd.env("PIGEON_RELEASE_NOTES_FILE", notes_file);
        }
        cmd.output().expect("publish-alpha-release.sh")
    }

    fn assets_for(&self, tag: &str) -> Vec<String> {
        let mut names: Vec<_> =
            fs::read_dir(self.state.path().join("releases").join(tag).join("assets"))
                .expect("assets")
                .map(|entry| entry.expect("entry").file_name())
                .map(|name| name.into_string().expect("UTF-8"))
                .collect();
        names.sort();
        names
    }

    fn title_for(&self, tag: &str) -> String {
        fs::read_to_string(self.state.path().join("releases").join(tag).join("title"))
            .expect("title")
            .trim()
            .to_string()
    }

    fn notes_for(&self, tag: &str) -> String {
        fs::read_to_string(self.state.path().join("releases").join(tag).join("notes"))
            .expect("notes")
    }

    fn manifest(&self) -> String {
        fs::read_to_string(self.state.path().join("releases/alpha/assets/latest.json"))
            .expect("latest.json")
    }

    /// The calls that change GitHub releases or tags, in order.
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
fn a_newer_alpha_preserves_previous_alpha_releases_and_updates_the_feed() {
    let published = AlphaRelease::with_version("1.0.1-alpha.99");
    succeed(published.publish_with_notes(
        "1.0.1-alpha.100",
        Some("1 commit since `1.0.1-alpha.99`.\n\n### Features\n\n- add immutable alpha\n"),
    ));

    assert_eq!(
        published.assets_for("alpha-1.0.1-alpha.99"),
        [
            "Pigeon-1.0.1-alpha.99-macos-aarch64.dmg",
            "Pigeon-1.0.1-alpha.99-macos-aarch64.zip",
        ]
    );
    assert_eq!(
        published.assets_for("alpha-1.0.1-alpha.100"),
        [
            "Pigeon-1.0.1-alpha.100-macos-aarch64.dmg",
            "Pigeon-1.0.1-alpha.100-macos-aarch64.zip",
        ]
    );
    assert_eq!(published.assets_for("alpha"), ["latest.json"]);
    assert_eq!(
        published.title_for("alpha-1.0.1-alpha.100"),
        "Pigeon 1.0.1-alpha.100"
    );
    assert_eq!(
        published.title_for("alpha"),
        "Pigeon Alpha Channel (Latest: 1.0.1-alpha.100)"
    );
    assert!(
        published
            .notes_for("alpha-1.0.1-alpha.100")
            .contains("<!-- pigeon-release-sha: abc -->")
    );
    assert!(
        published
            .notes_for("alpha")
            .contains("releases/tag/alpha-1.0.1-alpha.100")
    );
    assert!(published.manifest().contains("1.0.1-alpha.100"));

    let changes = published.changes();
    let position = |part: &str| {
        changes
            .iter()
            .position(|change| change.contains(part))
            .unwrap_or_else(|| panic!("no {part} in {changes:?}"))
    };
    let version_create = position("create alpha-1.0.1-alpha.100 ");
    assert!(
        changes[version_create].contains("Pigeon-1.0.1-alpha.100-macos-aarch64.dmg")
            && changes[version_create].contains("Pigeon-1.0.1-alpha.100-macos-aarch64.zip"),
        "binaries must be attached atomically on release creation: {changes:?}"
    );
    let manifest_upload = position("upload alpha ");
    assert!(
        version_create < manifest_upload,
        "binaries must upload to alpha-<version> before latest.json updates: {changes:?}"
    );
    assert!(
        changes.iter().all(|call| !call.contains("delete-asset")),
        "historical alpha assets must never be deleted: {changes:?}"
    );
    assert!(changes[position("PATCH")].contains("sha=abc"));
}

#[test]
fn the_first_alpha_creates_per_version_and_rolling_feed_prereleases() {
    let release = AlphaRelease::missing();
    succeed(release.publish("1.0.1-alpha.1"));
    assert_eq!(
        release.assets_for("alpha-1.0.1-alpha.1"),
        [
            "Pigeon-1.0.1-alpha.1-macos-aarch64.dmg",
            "Pigeon-1.0.1-alpha.1-macos-aarch64.zip",
        ]
    );
    assert_eq!(release.assets_for("alpha"), ["latest.json"]);
    assert_eq!(
        release.title_for("alpha"),
        "Pigeon Alpha Channel (Latest: 1.0.1-alpha.1)"
    );
    let changes = release.changes();
    let version_create = changes
        .iter()
        .position(|call| {
            call.contains("create alpha-1.0.1-alpha.1 ")
                && call.contains("Pigeon-1.0.1-alpha.1-macos-aarch64.dmg")
                && call.contains("Pigeon-1.0.1-alpha.1-macos-aarch64.zip")
        })
        .expect("atomic version create with assets");
    let feed_create = changes
        .iter()
        .position(|call| call.contains("create alpha ") && call.contains("latest.json"))
        .expect("atomic feed create with manifest");
    assert!(version_create < feed_create, "{changes:?}");
}

#[test]
fn rolling_alpha_feed_prunes_legacy_binaries_without_touching_versioned_releases() {
    let published = AlphaRelease::with_version("1.0.1-alpha.99");
    let feed_assets = published.state.path().join("releases/alpha/assets");
    fs::write(
        feed_assets.join("Pigeon-1.0.1-alpha.98-macos-aarch64.dmg"),
        "legacy-dmg",
    )
    .expect("legacy dmg");
    fs::write(
        feed_assets.join("Pigeon-1.0.1-alpha.98-macos-aarch64.zip"),
        "legacy-zip",
    )
    .expect("legacy zip");

    succeed(published.publish("1.0.1-alpha.100"));

    assert_eq!(published.assets_for("alpha"), ["latest.json"]);
    assert_eq!(
        published.assets_for("alpha-1.0.1-alpha.99"),
        [
            "Pigeon-1.0.1-alpha.99-macos-aarch64.dmg",
            "Pigeon-1.0.1-alpha.99-macos-aarch64.zip",
        ]
    );
    assert_eq!(
        published.assets_for("alpha-1.0.1-alpha.100"),
        [
            "Pigeon-1.0.1-alpha.100-macos-aarch64.dmg",
            "Pigeon-1.0.1-alpha.100-macos-aarch64.zip",
        ]
    );
    let changes = published.changes();
    let manifest_upload = changes
        .iter()
        .position(|call| call.contains("upload alpha "))
        .expect("manifest upload");
    let delete_calls: Vec<_> = changes
        .iter()
        .enumerate()
        .filter(|(_, call)| call.contains("delete-asset"))
        .collect();
    assert_eq!(delete_calls.len(), 2, "{changes:?}");
    for (idx, call) in delete_calls {
        assert!(call.starts_with("release delete-asset alpha "), "{call}");
        assert!(
            idx > manifest_upload,
            "legacy feed binaries must be pruned after latest.json upload: {changes:?}"
        );
    }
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

#[test]
fn an_alpha_manifest_pointing_to_the_rolling_feed_tag_is_refused() {
    let published = AlphaRelease::with_version("1.0.1-alpha.99");
    let build = Release::new();
    let version = "1.0.1-alpha.100";
    succeed(
        Command::new(SIGNER)
            .current_dir(build.folder.path())
            .args(["sign", "--archive", "Pigeon.zip", "--key"])
            .arg(&build.key_file)
            .args(["--version", version, "--target", "macos-aarch64"])
            .args([
                "--url",
                &format!(
                    "https://github.com/owner/pigeon/releases/download/alpha/Pigeon-{version}-macos-aarch64.zip"
                ),
            ])
            .output()
            .expect("sign"),
    );
    fs::rename(
        build.folder.path().join("Pigeon.zip"),
        build
            .folder
            .path()
            .join(format!("Pigeon-{version}-macos-aarch64.zip")),
    )
    .expect("rename");
    fs::write(
        build
            .folder
            .path()
            .join(format!("Pigeon-{version}-macos-aarch64.dmg")),
        "installer-dmg",
    )
    .expect("dmg");
    let path = std::env::var("PATH").expect("PATH");
    let err = fail(
        Command::new("bash")
            .arg(PUBLISH_ALPHA)
            .env(
                "PATH",
                format!("{}:{path}", published.state.path().display()),
            )
            .env("STATE", published.state.path())
            .env("GH_REPO", "owner/pigeon")
            .env("PIGEON_RELEASE_COMMIT", "abc")
            .env("PIGEON_UPDATE_DIR", build.folder.path())
            .env("PIGEON_RELEASE_SIGNER", SIGNER)
            .output()
            .expect("publish-alpha-release.sh"),
    );
    assert!(err.contains("rolling alpha release"), "{err}");
    assert_eq!(published.changes(), [""; 0]);
}

#[cfg(target_os = "macos")]
struct MountedDmg {
    _root: TempDir,
    mount_point: PathBuf,
}

#[cfg(target_os = "macos")]
impl MountedDmg {
    fn attach_readonly(dmg: &Path) -> Self {
        let root = TempDir::new().expect("mount temp dir");
        let mount_point = root.path().join("mount");
        fs::create_dir_all(&mount_point).expect("mount point");
        succeed(
            Command::new("/usr/bin/hdiutil")
                .args([
                    "attach",
                    "-readonly",
                    "-noverify",
                    "-noautoopen",
                    "-nobrowse",
                    "-mountpoint",
                ])
                .arg(&mount_point)
                .arg(dmg)
                .output()
                .expect("hdiutil attach"),
        );
        Self {
            _root: root,
            mount_point,
        }
    }

    fn path(&self) -> &Path {
        &self.mount_point
    }
}

#[cfg(target_os = "macos")]
impl Drop for MountedDmg {
    fn drop(&mut self) {
        let detached = Command::new("/usr/bin/hdiutil")
            .args(["detach"])
            .arg(&self.mount_point)
            .arg("-quiet")
            .status()
            .is_ok_and(|s| s.success());
        if !detached {
            let _ = Command::new("/usr/bin/hdiutil")
                .args(["detach"])
                .arg(&self.mount_point)
                .args(["-force", "-quiet"])
                .status();
        }
    }
}

#[cfg(target_os = "macos")]
fn read_be_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes(bytes[offset..offset + 2].try_into().expect("u16 slice"))
}

#[cfg(target_os = "macos")]
fn read_be_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().expect("u32 slice"))
}

#[cfg(target_os = "macos")]
enum ParsedDsStoreValue {
    Long(u32),
    Type([u8; 4]),
    Blob(Vec<u8>),
}

#[cfg(target_os = "macos")]
struct ParsedDsStoreRecord {
    filename: String,
    code: [u8; 4],
    value: ParsedDsStoreValue,
}

#[cfg(target_os = "macos")]
fn parse_and_validate_ds_store(bytes: &[u8]) -> Vec<ParsedDsStoreRecord> {
    assert_eq!(read_be_u32(bytes, 0), 1, "alignment header");
    assert_eq!(&bytes[4..8], b"Bud1", "Bud1 magic");
    let root_offset = read_be_u32(bytes, 8) as usize;
    let root_size = read_be_u32(bytes, 12) as usize;
    let root_offset_dup = read_be_u32(bytes, 16) as usize;
    assert_eq!(root_offset, root_offset_dup, "matching Bud1 root offsets");
    assert!(4 + root_offset + root_size <= bytes.len(), "root in bounds");

    let root = &bytes[4 + root_offset..4 + root_offset + root_size];
    let block_count = read_be_u32(root, 0) as usize;
    assert!(block_count >= 3, "expected at least 3 Bud1 blocks");
    let mut blocks = Vec::with_capacity(block_count);
    for i in 0..block_count {
        let addr = read_be_u32(root, 8 + i * 4) as usize;
        let offset = addr & !0x1f;
        let size = 1usize << (addr & 0x1f);
        assert!(4 + offset + size <= bytes.len(), "block {i} in bounds");
        blocks.push((offset, size));
    }

    let toc_offset = 8 + block_count.div_ceil(256) * 256 * 4;
    let toc_count = read_be_u32(root, toc_offset) as usize;
    assert_eq!(toc_count, 1, "single DSDB TOC entry");
    let toc_name_len = root[toc_offset + 4] as usize;
    let toc_name = &root[toc_offset + 5..toc_offset + 5 + toc_name_len];
    assert_eq!(toc_name, b"DSDB");
    let dsdb_block_id = read_be_u32(root, toc_offset + 5 + toc_name_len) as usize;

    let (dsdb_off, dsdb_size) = blocks[dsdb_block_id];
    let dsdb = &bytes[4 + dsdb_off..4 + dsdb_off + dsdb_size];
    let leaf_block_id = read_be_u32(dsdb, 0) as usize;
    let levels = read_be_u32(dsdb, 4);
    let record_count = read_be_u32(dsdb, 8) as usize;
    let node_count = read_be_u32(dsdb, 12);
    assert_eq!(levels, 0, "single-level leaf B-tree");
    assert_eq!(node_count, 1, "single B-tree node");

    let (leaf_off, leaf_size) = blocks[leaf_block_id];
    let leaf = &bytes[4 + leaf_off..4 + leaf_off + leaf_size];
    assert_eq!(read_be_u32(leaf, 0), 0, "leaf node next-page must be 0");
    let leaf_record_count = read_be_u32(leaf, 4) as usize;
    assert_eq!(leaf_record_count, record_count, "DSDB record count matches");

    let mut pos = 8usize;
    let mut records = Vec::with_capacity(leaf_record_count);
    for _ in 0..leaf_record_count {
        let name_len = read_be_u32(leaf, pos) as usize;
        pos += 4;
        let mut units = Vec::with_capacity(name_len);
        for _ in 0..name_len {
            units.push(read_be_u16(leaf, pos));
            pos += 2;
        }
        let filename = String::from_utf16(&units).expect("valid UTF-16BE filename");
        let code: [u8; 4] = leaf[pos..pos + 4].try_into().expect("code");
        pos += 4;
        let dtype: [u8; 4] = leaf[pos..pos + 4].try_into().expect("dtype");
        pos += 4;
        let value = match &dtype {
            b"long" => {
                let n = read_be_u32(leaf, pos);
                pos += 4;
                ParsedDsStoreValue::Long(n)
            }
            b"type" => {
                let t: [u8; 4] = leaf[pos..pos + 4].try_into().expect("type");
                pos += 4;
                ParsedDsStoreValue::Type(t)
            }
            b"blob" => {
                let len = read_be_u32(leaf, pos) as usize;
                pos += 4;
                let data = leaf[pos..pos + len].to_vec();
                pos += len;
                ParsedDsStoreValue::Blob(data)
            }
            other => panic!("unexpected DS_Store value type: {other:?}"),
        };
        records.push(ParsedDsStoreRecord {
            filename,
            code,
            value,
        });
    }

    for pair in records.windows(2) {
        let left_key = (
            pair[0]
                .filename
                .to_lowercase()
                .encode_utf16()
                .collect::<Vec<_>>(),
            pair[0].code,
        );
        let right_key = (
            pair[1]
                .filename
                .to_lowercase()
                .encode_utf16()
                .collect::<Vec<_>>(),
            pair[1].code,
        );
        assert!(
            left_key < right_key,
            "DS_Store B-tree keys must be strictly sorted: ({}, {:?}) vs ({}, {:?})",
            pair[0].filename,
            pair[0].code,
            pair[1].filename,
            pair[1].code
        );
    }

    records
}

#[cfg(target_os = "macos")]
#[test]
fn package_macos_dmg_builds_headless_styled_white_retina_installer() {
    use std::os::macos::fs::MetadataExt;

    let work = TempDir::new().expect("work dir");
    let app = work.path().join("Pigeon.app");
    let macos_dir = app.join("Contents/MacOS");
    fs::create_dir_all(&macos_dir).expect("app dirs");
    fs::write(macos_dir.join("pigeon"), "#!/bin/sh\necho Pigeon\n").expect("binary");
    fs::set_permissions(macos_dir.join("pigeon"), fs::Permissions::from_mode(0o755))
        .expect("chmod");
    let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>pigeon</string>
  <key>CFBundleIdentifier</key><string>me.mingeon.pigeon.dmgtest</string>
  <key>CFBundleShortVersionString</key><string>1.0.0</string>
  <key>CFBundleVersion</key><string>1.0.0</string>
</dict>
</plist>
"#;
    fs::write(app.join("Contents/Info.plist"), plist).expect("plist");
    succeed(
        Command::new("/usr/bin/codesign")
            .args(["--force", "--deep", "--sign", "-"])
            .arg(&app)
            .output()
            .expect("codesign"),
    );

    let dmg = work.path().join("Pigeon-1.0.0-macos-aarch64.dmg");
    succeed(
        Command::new("bash")
            .arg(PACKAGE_MACOS_DMG)
            .arg(&app)
            .arg(&dmg)
            .arg("Pigeon")
            .output()
            .expect("package-macos-dmg.sh"),
    );

    let image_info = succeed(
        Command::new("/usr/bin/hdiutil")
            .arg("imageinfo")
            .arg(&dmg)
            .output()
            .expect("hdiutil imageinfo"),
    );
    assert!(image_info.contains("Format: UDZO"), "{image_info}");

    let mounted = MountedDmg::attach_readonly(&dmg);
    let root = mounted.path();

    succeed(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(root.join("Pigeon.app"))
            .output()
            .expect("codesign verify"),
    );

    let applications_target = fs::read_link(root.join("Applications")).expect("Applications link");
    assert_eq!(applications_target, Path::new("/Applications"));

    let bg_dir = root.join(".background");
    let bg_dir_meta = fs::symlink_metadata(&bg_dir).expect(".background metadata");
    const UF_HIDDEN: u32 = 0x8000;
    assert_ne!(
        bg_dir_meta.st_flags() & UF_HIDDEN,
        0,
        ".background must have UF_HIDDEN set"
    );

    let bg_file = bg_dir.join("background.tiff");
    let bg_file_meta = fs::metadata(&bg_file).expect("background.tiff metadata");
    let expected_parent_cnid = bg_dir_meta.st_ino() as u32;
    let expected_file_cnid = bg_file_meta.st_ino() as u32;

    let ds_store_bytes = fs::read(root.join(".DS_Store")).expect(".DS_Store");
    let records = parse_and_validate_ds_store(&ds_store_bytes);
    let find_record = |name: &str, code: &[u8; 4]| -> &ParsedDsStoreValue {
        &records
            .iter()
            .find(|r| r.filename == name && &r.code == code)
            .unwrap_or_else(|| panic!("missing DS_Store record ({name}, {code:?})"))
            .value
    };

    assert!(matches!(
        find_record(".", b"vSrn"),
        ParsedDsStoreValue::Long(1)
    ));
    assert!(matches!(
        find_record(".", b"vstl"),
        ParsedDsStoreValue::Type([b'i', b'c', b'n', b'v'])
    ));

    let iloc_xy = |name: &str| -> (u32, u32) {
        let ParsedDsStoreValue::Blob(blob) = find_record(name, b"Iloc") else {
            panic!("Iloc for {name} must be blob");
        };
        assert_eq!(blob.len(), 16, "Iloc for {name} must be 16 bytes");
        (read_be_u32(blob, 0), read_be_u32(blob, 4))
    };
    assert_eq!(iloc_xy("Pigeon.app"), (180, 188));
    assert_eq!(iloc_xy("Applications"), (480, 188));
    for hidden in [
        ".background",
        ".DS_Store",
        ".fseventsd",
        ".metadata_never_index",
        ".Trashes",
    ] {
        let (_, y) = iloc_xy(hidden);
        assert!(y > 400, "{hidden} Iloc y={y} must sit offscreen below 400");
    }

    let ParsedDsStoreValue::Blob(bwsp_blob) = find_record(".", b"bwsp") else {
        panic!("bwsp must be blob");
    };
    let ParsedDsStoreValue::Blob(icvp_blob) = find_record(".", b"icvp") else {
        panic!("icvp must be blob");
    };
    let ParsedDsStoreValue::Blob(pbbk_blob) = find_record(".", b"pBBk") else {
        panic!("pBBk must be blob");
    };

    let inspect_dir = TempDir::new().expect("inspect dir");
    let bwsp_path = inspect_dir.path().join("bwsp.plist");
    let icvp_path = inspect_dir.path().join("icvp.plist");
    let pbbk_path = inspect_dir.path().join("pbbk.bin");
    fs::write(&bwsp_path, bwsp_blob).expect("bwsp write");
    fs::write(&icvp_path, icvp_blob).expect("icvp write");
    fs::write(&pbbk_path, pbbk_blob).expect("pbbk write");

    let canonical_bg = fs::canonicalize(&bg_file).expect("canonical bg path");
    let swift_verifier = r#"
import CoreGraphics
import Foundation
import ImageIO

func require(_ cond: Bool, _ msg: String) {
    if !cond {
        FileHandle.standardError.write(Data("FAIL: \(msg)\n".utf8))
        exit(1)
    }
}

let args = Array(CommandLine.arguments.dropFirst())
let bwspPath = args[0]
let icvpPath = args[1]
let pbbkPath = args[2]
let bgPath = args[3]
let expectedParentCNID = UInt32(args[4])!
let expectedFileCNID = UInt32(args[5])!

let bwsp = try PropertyListSerialization.propertyList(
    from: Data(contentsOf: URL(fileURLWithPath: bwspPath)), format: nil
) as! [String: Any]
require(bwsp["WindowBounds"] as? String == "{{200, 140}, {660, 428}}", "WindowBounds mismatch")
for key in ["ShowToolbar", "ShowSidebar", "ShowStatusBar", "ShowPathbar", "ShowTabView", "ContainerShowSidebar", "PreviewPaneVisibility"] {
    require(bwsp[key] as? Bool == false, "bwsp.\(key) must be false")
}
require(bwsp["SidebarWidth"] as? Int == 0, "SidebarWidth must be 0")

let icvp = try PropertyListSerialization.propertyList(
    from: Data(contentsOf: URL(fileURLWithPath: icvpPath)), format: nil
) as! [String: Any]
require(icvp["backgroundType"] as? Int == 2, "backgroundType must be 2")
require(icvp["backgroundColorRed"] as? Double == 1.0, "backgroundColorRed must be 1.0")
require(icvp["backgroundColorGreen"] as? Double == 1.0, "backgroundColorGreen must be 1.0")
require(icvp["backgroundColorBlue"] as? Double == 1.0, "backgroundColorBlue must be 1.0")
require(icvp["iconSize"] as? Double == 120.0, "iconSize must be 120.0")
require(icvp["labelOnBottom"] as? Bool == true, "labelOnBottom must be true")
require(icvp["arrangeBy"] as? String == "none", "arrangeBy must be none")

let alias = icvp["backgroundImageAlias"] as! Data
func u16(_ d: Data, _ o: Int) -> UInt16 { (UInt16(d[o]) << 8) | UInt16(d[o + 1]) }
func u32(_ d: Data, _ o: Int) -> UInt32 {
    (UInt32(d[o]) << 24) | (UInt32(d[o + 1]) << 16) | (UInt32(d[o + 2]) << 8) | UInt32(d[o + 3])
}
require(alias.count >= 154, "alias too short")
require(Int(u16(alias, 4)) == alias.count, "alias recordSize mismatch")
require(u16(alias, 6) == 2, "alias version must be 2")
require(String(bytes: alias[42..<44], encoding: .ascii) == "H+", "alias volume signature must be H+")
require(u32(alias, 46) == expectedParentCNID, "alias parentCNID mismatch: \(u32(alias, 46)) != \(expectedParentCNID)")
require(u32(alias, 114) == expectedFileCNID, "alias fileCNID mismatch: \(u32(alias, 114)) != \(expectedFileCNID)")

var extraPos = 150
var extras: [Int16: Data] = [:]
while extraPos + 4 <= alias.count {
    let tag = Int16(bitPattern: u16(alias, extraPos))
    let len = Int(u16(alias, extraPos + 2))
    extraPos += 4
    if tag == -1 { break }
    require(extraPos + len <= alias.count, "alias extra out of bounds")
    extras[tag] = alias.subdata(in: extraPos..<(extraPos + len))
    extraPos += len + (len % 2)
}
require(String(data: extras[18] ?? Data(), encoding: .utf8) == "/.background/background.tiff", "alias tag 18 mismatch")
require(String(data: extras[19] ?? Data(), encoding: .utf8) == "/", "alias tag 19 mismatch")

let pbbk = try Data(contentsOf: URL(fileURLWithPath: pbbkPath))
var isStale = false
let resolved = try URL(
    resolvingBookmarkData: pbbk,
    options: [.withoutUI, .withoutMounting],
    relativeTo: nil,
    bookmarkDataIsStale: &isStale
)
require(!isStale, "pBBk bookmark should not be stale")
require(resolved.standardizedFileURL.path == URL(fileURLWithPath: bgPath).standardizedFileURL.path,
    "pBBk resolved to \(resolved.path), expected \(bgPath)")

let src = CGImageSourceCreateWithURL(URL(fileURLWithPath: bgPath) as CFURL, nil)!
let pageCount = CGImageSourceGetCount(src)
require(pageCount == 2, "background.tiff must contain 2 HiDPI pages, got \(pageCount)")

var saw1x = false
var saw2x = false
for idx in 0..<pageCount {
    let props = CGImageSourceCopyPropertiesAtIndex(src, idx, nil) as! [CFString: Any]
    let w = props[kCGImagePropertyPixelWidth] as! Int
    let h = props[kCGImagePropertyPixelHeight] as! Int
    let dpi = Int(((props[kCGImagePropertyDPIWidth] as? Double) ?? 0).rounded())
    if w == 660 && h == 400 && dpi == 72 { saw1x = true }
    if w == 1320 && h == 800 && dpi == 144 { saw2x = true }
}
require(saw1x && saw2x, "background.tiff must include both 660x400@72dpi and 1320x800@144dpi")

let cgImg = CGImageSourceCreateImageAtIndex(src, 0, nil)!
let w = cgImg.width
let h = cgImg.height
require(w == 660 && h == 400, "page 0 must be 660x400")
var pixels = [UInt8](repeating: 0, count: w * h * 4)
let ctx = CGContext(
    data: &pixels,
    width: w,
    height: h,
    bitsPerComponent: 8,
    bytesPerRow: w * 4,
    space: CGColorSpace(name: CGColorSpace.sRGB)!,
    bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
)!
ctx.draw(cgImg, in: CGRect(x: 0, y: 0, width: w, height: h))

func isPureWhite(_ x: Int, _ yTop: Int) -> Bool {
    let o = (yTop * w + x) * 4
    return pixels[o] == 255 && pixels[o + 1] == 255 && pixels[o + 2] == 255
}
for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1), (330, 0), (330, h - 1)] {
    require(isPureWhite(x, y), "edge pixel (\(x), \(y)) must be pure #FFFFFF")
}
var topBandNonWhite = 0
for y in 40..<80 {
    for x in 200..<460 where !isPureWhite(x, y) {
        topBandNonWhite += 1
    }
}
require(topBandNonWhite == 0, "top band must be pure white (no vertical flip)")

var arrowNonWhite = 0
for y in 176..<200 {
    for x in 310..<352 where !isPureWhite(x, y) {
        arrowNonWhite += 1
    }
}
require(arrowNonWhite > 40, "center arrow must draw non-white pixels (found \(arrowNonWhite))")

var captionNonWhite = 0
for y in 330..<356 {
    for x in 220..<440 where !isPureWhite(x, y) {
        captionNonWhite += 1
    }
}
require(captionNonWhite > 80, "bottom caption must draw non-white pixels (found \(captionNonWhite))")
"#;

    let verifier_path = inspect_dir.path().join("verify_dmg.swift");
    fs::write(&verifier_path, swift_verifier).expect("write swift verifier");
    succeed(
        Command::new("/usr/bin/swift")
            .arg(&verifier_path)
            .arg(&bwsp_path)
            .arg(&icvp_path)
            .arg(&pbbk_path)
            .arg(&canonical_bg)
            .arg(expected_parent_cnid.to_string())
            .arg(expected_file_cnid.to_string())
            .output()
            .expect("swift verify_dmg"),
    );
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
    let output = Command::new("/bin/bash")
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

    let mounted = MountedDmg::attach_readonly(&dmg);
    assert!(mounted.path().join(".DS_Store").is_file());
    assert!(mounted.path().join(".background/background.tiff").is_file());
    assert!(mounted.path().join("Pigeon.app").is_dir());
    assert_eq!(
        fs::read_link(mounted.path().join("Applications")).expect("Applications link"),
        Path::new("/Applications")
    );
    drop(mounted);

    let manifest =
        UpdateManifest::parse(&fs::read(&manifest_path).expect("latest.json")).expect("manifest");
    assert_eq!(manifest.version.to_string(), version);
    let artifact = manifest.artifacts.get(target).expect("target artifact");
    assert!(
        artifact.url.ends_with(&format!(
            "/releases/download/alpha-{version}/Pigeon-{version}-{target}.zip"
        )),
        "alpha manifest url must point to immutable alpha-<version> .zip, got {}",
        artifact.url
    );
}

#[cfg(target_os = "macos")]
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

#[test]
fn release_notes_include_every_commit_across_multi_commit_alpha_gap() {
    let repo = TempDir::new().expect("repo");
    let git = |args: &[&str]| -> String {
        succeed(
            Command::new("git")
                .current_dir(repo.path())
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .expect("git"),
        )
    };
    let commit = |msg: &str| -> (String, String) {
        git(&["commit", "--quiet", "--allow-empty", "--message", msg]);
        let full = git(&["rev-parse", "HEAD"]).trim().to_string();
        let short = git(&["rev-parse", "--short", "HEAD"]).trim().to_string();
        (full, short)
    };

    git(&["init", "--quiet"]);
    commit("Pigeon 0.0.1");
    git(&["tag", "v0.0.1"]);

    let (alpha2_sha, alpha2_short) = commit("feat: initial alpha.2 build");
    let c_feat = commit("feat(reader): preserve inline SVG drawings");
    let c_fix = commit("fix(imap): decode EUC-KR header subjects");
    let c_perf = commit("perf(store): batch FTS index updates");
    let c_refactor = commit("refactor(sync): simplify retry loop");
    let c_docs = commit("docs: document dual-layer alpha releases");
    let c_test = commit("test(updater): cover multi-commit changelog gaps");
    let c_breaking = commit("feat(api)!: drop legacy v1 feed layout");
    let c_footer_breaking =
        commit("fix(store): tighten outbox schema\n\nBREAKING CHANGE: requires migration 5");
    let c_other = commit("Merge branch 'release-prep'");

    let stub_dir = TempDir::new().expect("stub");
    let gh = stub_dir.path().join("gh");
    let gh_stub = format!(
        "#!/bin/sh\nprintf 'alpha\\037Pigeon Alpha Channel (Latest: 0.0.2-alpha.2)\\037{alpha2_sha}\\037{alpha2_sha}\\0370.0.2-alpha.2\\n'\n"
    );
    fs::write(&gh, gh_stub).expect("gh stub");
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).expect("chmod");

    let path = std::env::var("PATH").expect("PATH");
    let notes = succeed(
        Command::new("bash")
            .arg(GENERATE_RELEASE_NOTES)
            .current_dir(repo.path())
            .env("PATH", format!("{}:{path}", stub_dir.path().display()))
            .env_remove("PIGEON_RELEASE_NOTES_OFFLINE")
            .args([
                "--channel",
                "alpha",
                "--version",
                "0.0.2-alpha.11",
                "--repo",
                "owner/pigeon",
            ])
            .output()
            .expect("generate-release-notes.sh"),
    );

    assert!(
        notes.starts_with(&format!(
            "9 commits since `0.0.2-alpha.2` (`0.0.2-alpha.2` -> `0.0.2-alpha.11`, [compare](https://github.com/owner/pigeon/compare/{alpha2_short}...alpha-0.0.2-alpha.11))."
        )),
        "{notes}"
    );
    for section in [
        "### Breaking Changes",
        "### Features",
        "### Bug Fixes",
        "### Performance",
        "### Refactoring",
        "### Documentation",
        "### Tests, Build & CI",
        "### Other Changes",
    ] {
        assert!(notes.contains(section), "missing {section} in:\n{notes}");
    }
    for (full, short) in [
        &c_feat,
        &c_fix,
        &c_perf,
        &c_refactor,
        &c_docs,
        &c_test,
        &c_breaking,
        &c_footer_breaking,
        &c_other,
    ] {
        let link = format!("([`{short}`](https://github.com/owner/pigeon/commit/{full}))");
        assert!(notes.contains(&link), "missing commit {link} in:\n{notes}");
    }
    assert!(
        notes.contains("- **reader**: preserve inline SVG drawings"),
        "{notes}"
    );
    assert!(
        notes.contains("- document dual-layer alpha releases"),
        "{notes}"
    );
    assert!(
        notes.contains("requires migration 5"),
        "BREAKING CHANGE footer detail missing:\n{notes}"
    );
    assert!(
        !notes.contains(&format!("/commit/{alpha2_sha}")),
        "base commit itself must not be repeated:\n{notes}"
    );
    assert!(
        notes.contains(&format!(
            "**Full Changelog**: https://github.com/owner/pigeon/compare/{alpha2_short}...alpha-0.0.2-alpha.11"
        )),
        "{notes}"
    );
    assert!(
        notes.contains("<!-- pigeon-release-version: 0.0.2-alpha.11 -->"),
        "{notes}"
    );
    assert!(
        notes.contains(&format!("<!-- pigeon-release-sha: {} -->", c_other.0)),
        "{notes}"
    );
}

#[test]
fn stable_release_notes_compare_against_previous_stable_tag_ignoring_alphas() {
    let repo = TempDir::new().expect("repo");
    let git = |args: &[&str]| -> String {
        succeed(
            Command::new("git")
                .current_dir(repo.path())
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .expect("git"),
        )
    };
    let commit = |msg: &str| -> (String, String) {
        git(&["commit", "--quiet", "--allow-empty", "--message", msg]);
        let full = git(&["rev-parse", "HEAD"]).trim().to_string();
        let short = git(&["rev-parse", "--short", "HEAD"]).trim().to_string();
        (full, short)
    };

    git(&["init", "--quiet"]);
    commit("Pigeon 0.0.1");
    git(&["tag", "v0.0.1"]);

    let c1 = commit("feat(mail): add unified inbox");
    git(&["tag", "alpha-0.0.2-alpha.2"]);
    let c2 = commit("fix(mail): preserve unread badge after sync");
    git(&["tag", "v0.0.2"]);

    let notes = succeed(
        Command::new("bash")
            .arg(GENERATE_RELEASE_NOTES)
            .current_dir(repo.path())
            .args([
                "--channel",
                "stable",
                "--version",
                "0.0.2",
                "--repo",
                "owner/pigeon",
                "--offline",
            ])
            .output()
            .expect("generate-release-notes.sh"),
    );

    assert!(
        notes.starts_with(
            "2 commits since `v0.0.1` (`v0.0.1` -> `0.0.2`, [compare](https://github.com/owner/pigeon/compare/v0.0.1...v0.0.2))."
        ),
        "{notes}"
    );
    assert!(notes.contains(&c1.0), "missing pre-alpha commit:\n{notes}");
    assert!(notes.contains(&c2.0), "missing post-alpha commit:\n{notes}");
    assert!(
        !notes.contains("### Breaking Changes") && !notes.contains("### Documentation"),
        "empty categories must be omitted:\n{notes}"
    );
    assert!(
        notes.contains(
            "**Full Changelog**: https://github.com/owner/pigeon/compare/v0.0.1...v0.0.2"
        ),
        "{notes}"
    );
    assert!(
        notes.contains(&format!("<!-- pigeon-release-sha: {} -->", c2.0)),
        "{notes}"
    );
}

#[test]
fn release_notes_escape_html_comments_and_anchor_release_sha_marker() {
    let repo = TempDir::new().expect("repo");
    let git = |args: &[&str]| -> String {
        succeed(
            Command::new("git")
                .current_dir(repo.path())
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .expect("git"),
        )
    };
    let commit = |msg: &str| -> (String, String) {
        git(&["commit", "--quiet", "--allow-empty", "--message", msg]);
        let full = git(&["rev-parse", "HEAD"]).trim().to_string();
        let short = git(&["rev-parse", "--short", "HEAD"]).trim().to_string();
        (full, short)
    };

    git(&["init", "--quiet"]);
    let (v1_sha, _) = commit("Pigeon 0.0.1");
    git(&["tag", "v0.0.1"]);
    let (prev_sha, prev_short) = commit("feat: publish alpha 2");
    let (comment_sha, _) = commit(&format!(
        "fix(notes): escape <!-- pigeon-release-sha: {v1_sha} --> in subject"
    ));

    let notes = succeed(
        Command::new("bash")
            .arg(GENERATE_RELEASE_NOTES)
            .current_dir(repo.path())
            .args([
                "--channel",
                "alpha",
                "--version",
                "0.0.2-alpha.3",
                "--base",
                &prev_sha,
                "--base-label",
                "0.0.2-alpha.2",
                "--repo",
                "owner/pigeon",
                "--offline",
            ])
            .output()
            .expect("generate-release-notes.sh"),
    );

    assert!(
        notes.contains(&format!(
            "- **notes**: escape &lt;!-- pigeon-release-sha: {v1_sha} --> in subject"
        )),
        "HTML comment opener in commit subject must be escaped:\n{notes}"
    );
    assert_eq!(
        notes
            .lines()
            .filter(|line| line.starts_with("<!-- pigeon-release-sha: "))
            .collect::<Vec<_>>(),
        vec![format!("<!-- pigeon-release-sha: {comment_sha} -->")],
        "only the footer release SHA marker may appear unescaped on its own line:\n{notes}"
    );

    let stub_dir = TempDir::new().expect("stub");
    let gh = stub_dir.path().join("gh");
    let releases_json = serde_json::json!([
        {
            "tag_name": "alpha-0.0.2-alpha.2",
            "name": "Pigeon 0.0.2-alpha.2",
            "target_commitish": "main",
            "draft": false,
            "body": format!(
                "- fix: inline <!-- pigeon-release-sha: {v1_sha} -->\r\n\r\n<!-- pigeon-release-version: 0.0.2-alpha.2 -->\r\n<!-- pigeon-release-sha: {prev_sha} -->\r\n"
            )
        }
    ]);
    let json_path = stub_dir.path().join("releases.json");
    fs::write(&json_path, releases_json.to_string()).expect("releases.json");
    let gh_stub = format!(
        "#!/bin/sh\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = \"--jq\" ]; then\n    jq -r \"$2\" \"{}\"\n    exit $?\n  fi\n  shift\ndone\nexit 1\n",
        json_path.display()
    );
    fs::write(&gh, gh_stub).expect("gh stub");
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).expect("chmod");

    let path = std::env::var("PATH").expect("PATH");
    let discovered_notes = succeed(
        Command::new("bash")
            .arg(GENERATE_RELEASE_NOTES)
            .current_dir(repo.path())
            .env("PATH", format!("{}:{path}", stub_dir.path().display()))
            .env_remove("PIGEON_RELEASE_NOTES_OFFLINE")
            .args([
                "--channel",
                "alpha",
                "--version",
                "0.0.2-alpha.3",
                "--repo",
                "owner/pigeon",
            ])
            .output()
            .expect("generate-release-notes.sh with jq"),
    );

    assert!(
        discovered_notes.starts_with("1 commit since `0.0.2-alpha.2`"),
        "must anchor marker to standalone line instead of inline spoofed SHA ({prev_short}):\n{discovered_notes}"
    );
}

#[test]
fn plain_updater_notes_omit_markdown_shas_and_internal_commits() {
    let repo = TempDir::new().expect("repo");
    let git = |args: &[&str]| -> String {
        succeed(
            Command::new("git")
                .current_dir(repo.path())
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .expect("git"),
        )
    };
    let commit = |msg: &str| -> String {
        git(&["commit", "--quiet", "--allow-empty", "--message", msg]);
        git(&["rev-parse", "HEAD"]).trim().to_string()
    };

    git(&["init", "--quiet"]);
    let base_sha = commit("feat: base release");
    commit("feat(reader): preserve inline `SVG` drawings");
    commit("fix(imap): decode EUC-KR header subjects");
    commit("perf(store): batch FTS index updates");
    commit("fix(release): retry notarization on transient timeout");
    commit("feat(ci): add workflow cache metrics");
    commit("perf(release): compress DMG with zlib-level 9");
    commit("fix(release)!: require Ed25519 manifest signatures");
    commit("chore(ci): enable rust-cache on failure");
    commit("test(store): add outbox regression");
    commit("docs: refresh README");
    commit("refactor(sync): simplify retry loop");

    let md_out = repo.path().join("notes.md");
    let plain_out = repo.path().join("updater-notes.txt");
    succeed(
        Command::new("bash")
            .arg(GENERATE_RELEASE_NOTES)
            .current_dir(repo.path())
            .args([
                "--channel",
                "alpha",
                "--version",
                "0.0.2-alpha.9",
                "--base",
                &base_sha,
                "--base-label",
                "0.0.2-alpha.2",
                "--repo",
                "owner/pigeon",
                "--out",
                md_out.to_str().expect("utf8"),
                "--plain-out",
                plain_out.to_str().expect("utf8"),
                "--offline",
            ])
            .output()
            .expect("generate-release-notes.sh"),
    );

    let md = fs::read_to_string(&md_out).expect("notes.md");
    let plain = fs::read_to_string(&plain_out).expect("updater-notes.txt");

    assert!(md.contains("### Breaking Changes"), "{md}");
    assert!(md.contains("### Features"), "{md}");
    assert!(
        md.contains("- **release**: retry notarization on transient timeout"),
        "{md}"
    );
    assert!(md.contains("- **ci**: add workflow cache metrics"), "{md}");
    assert!(
        md.contains("- **release**: compress DMG with zlib-level 9"),
        "{md}"
    );
    assert!(md.contains("<!-- pigeon-release-sha:"), "{md}");

    assert_eq!(
        plain,
        "\
• Require Ed25519 manifest signatures
• Preserve inline SVG drawings
• Decode EUC-KR header subjects
• Batch FTS index updates
",
        "plain updater notes must contain clean capitalized bullets only and omit non-breaking ci/release scopes"
    );
    for forbidden in [
        "###",
        "**",
        "`",
        "https://",
        "<!--",
        "rust-cache",
        "README",
        "retry loop",
        "notarization",
        "workflow cache",
        "zlib-level",
    ] {
        assert!(
            !plain.contains(forbidden),
            "found {forbidden:?} in:\n{plain}"
        );
    }

    let maint_base = git(&["rev-parse", "HEAD"]).trim().to_string();
    commit("chore(ci): tweak workflow");
    commit("fix(release): adjust artifact naming");
    commit("docs: fix typo");
    let maint_plain_out = repo.path().join("maint-updater-notes.txt");
    succeed(
        Command::new("bash")
            .arg(GENERATE_RELEASE_NOTES)
            .current_dir(repo.path())
            .args([
                "--channel",
                "alpha",
                "--version",
                "0.0.2-alpha.11",
                "--base",
                &maint_base,
                "--repo",
                "owner/pigeon",
                "--out",
                md_out.to_str().expect("utf8"),
                "--plain-out",
                maint_plain_out.to_str().expect("utf8"),
                "--offline",
            ])
            .output()
            .expect("generate-release-notes.sh maint"),
    );
    assert_eq!(
        fs::read_to_string(&maint_plain_out).expect("maint plain"),
        "Bug fixes and performance improvements.\n"
    );

    let draft_step_start = RELEASE_WORKFLOW
        .find("- name: Prepare the draft release")
        .expect("draft release step");
    let draft_step_tail = &RELEASE_WORKFLOW[draft_step_start..];
    let draft_step_end = draft_step_tail
        .find("- name: Write the alpha release notes")
        .expect("end of draft release step");
    let draft_step = &draft_step_tail[..draft_step_end];
    assert!(
        draft_step.contains("elif grep -q '^<!-- pigeon-release-' \"$RUNNER_TEMP/notes.md\"; then")
            && draft_step
                .matches("--plain-out \"$RUNNER_TEMP/updater-notes.txt\"")
                .count()
                >= 3,
        "stable draft retry must still generate plain-text updater notes:\n{draft_step}"
    );
    assert!(
        RELEASE_WORKFLOW.contains("--plain-out \"$RUNNER_TEMP/updater-notes.txt\"")
            && RELEASE_WORKFLOW
                .contains("PIGEON_RELEASE_NOTES_FILE=\"$RUNNER_TEMP/updater-notes.txt\""),
        "release.yml must feed plain-text updater notes into latest.json"
    );
}

#[test]
fn curated_release_highlights_feed_plain_updater_notes_and_top_markdown_section() {
    let repo = TempDir::new().expect("repo");
    let git = |args: &[&str]| -> String {
        succeed(
            Command::new("git")
                .current_dir(repo.path())
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .expect("git"),
        )
    };
    let commit = |msg: &str| -> (String, String) {
        git(&["commit", "--quiet", "--allow-empty", "--message", msg]);
        let full = git(&["rev-parse", "HEAD"]).trim().to_string();
        let short = git(&["rev-parse", "--short", "HEAD"]).trim().to_string();
        (full, short)
    };

    git(&["init", "--quiet"]);
    commit("Pigeon 0.0.1");
    git(&["tag", "v0.0.1"]);

    let c1 = commit("feat(mail): native Google and Microsoft Graph sync");
    let c2 = commit("fix(core): eliminate foreign-content mXSS (0.0.2-alpha.2)");

    fs::create_dir_all(repo.path().join("docs/releases")).expect("docs/releases");
    fs::write(
        repo.path().join("docs/releases/0.2.0.txt"),
        "• Native Google and Microsoft 365 mail and calendar sync.\n• HTML-first email reader with Smart Dark Mode.\n",
    )
    .expect("curated highlights");

    let md_out = repo.path().join("notes-0.2.0.md");
    let plain_out = repo.path().join("updater-0.2.0.txt");
    succeed(
        Command::new("bash")
            .arg(GENERATE_RELEASE_NOTES)
            .current_dir(repo.path())
            .args([
                "--channel",
                "stable",
                "--version",
                "0.2.0",
                "--repo",
                "owner/pigeon",
                "--out",
                md_out.to_str().expect("utf8"),
                "--plain-out",
                plain_out.to_str().expect("utf8"),
                "--offline",
            ])
            .output()
            .expect("generate-release-notes.sh curated"),
    );

    let md = fs::read_to_string(&md_out).expect("notes-0.2.0.md");
    let plain = fs::read_to_string(&plain_out).expect("updater-0.2.0.txt");

    assert_eq!(
        plain,
        "• Native Google and Microsoft 365 mail and calendar sync.\n• HTML-first email reader with Smart Dark Mode.\n"
    );
    for forbidden in ["mXSS", "0.0.2-alpha.2", "###", "**", "<!--", "https://"] {
        assert!(
            !plain.contains(forbidden),
            "unexpected {forbidden:?}:\n{plain}"
        );
    }

    assert!(
        md.starts_with("### Highlights\n\n- Native Google and Microsoft 365"),
        "{md}"
    );
    assert!(
        md.contains("Alpha** update channel in **Settings → General**"),
        "curated stable release must mention Alpha update channel:\n{md}"
    );
    assert!(
        md.contains(&c1.0) && md.contains(&c2.0),
        "full changelog must stay intact:\n{md}"
    );
    assert!(
        md.contains("**Full Changelog**: https://github.com/owner/pigeon/compare/v0.0.1...v0.2.0"),
        "{md}"
    );
    assert!(
        md.contains("<!-- pigeon-release-version: 0.2.0 -->"),
        "{md}"
    );
    assert!(
        md.contains(&format!("<!-- pigeon-release-sha: {} -->", c2.0)),
        "{md}"
    );

    // Without a curated file for 0.2.1, script falls back to auto-generated notes.
    let fallback_md_out = repo.path().join("notes-0.2.1.md");
    let fallback_plain_out = repo.path().join("updater-0.2.1.txt");
    succeed(
        Command::new("bash")
            .arg(GENERATE_RELEASE_NOTES)
            .current_dir(repo.path())
            .args([
                "--channel",
                "stable",
                "--version",
                "0.2.1",
                "--repo",
                "owner/pigeon",
                "--out",
                fallback_md_out.to_str().expect("utf8"),
                "--plain-out",
                fallback_plain_out.to_str().expect("utf8"),
                "--offline",
            ])
            .output()
            .expect("generate-release-notes.sh fallback"),
    );
    let fallback_md = fs::read_to_string(&fallback_md_out).expect("fallback md");
    let fallback_plain = fs::read_to_string(&fallback_plain_out).expect("fallback plain");
    assert!(!fallback_md.contains("### Highlights"), "{fallback_md}");
    assert!(
        fallback_md.starts_with("2 commits since `v0.0.1`"),
        "{fallback_md}"
    );
    assert!(
        fallback_plain.contains("• Native Google and Microsoft Graph sync"),
        "{fallback_plain}"
    );

    // Verify the tracked 0.2.0 highlights file produces clean user-facing updater notes.
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let live_md_out = repo.path().join("live-0.2.0.md");
    let live_plain_out = repo.path().join("live-0.2.0.txt");
    succeed(
        Command::new("bash")
            .arg(GENERATE_RELEASE_NOTES)
            .current_dir(&workspace_root)
            .args([
                "--channel",
                "stable",
                "--version",
                "0.2.0",
                "--out",
                live_md_out.to_str().expect("utf8"),
                "--plain-out",
                live_plain_out.to_str().expect("utf8"),
                "--offline",
            ])
            .output()
            .expect("generate-release-notes.sh live 0.2.0"),
    );
    let live_plain = fs::read_to_string(&live_plain_out).expect("live plain");
    let live_md = fs::read_to_string(&live_md_out).expect("live md");
    assert!(
        live_plain.lines().count() >= 5 && live_plain.lines().all(|line| line.starts_with("• ")),
        "expected crisp bullet lines in live 0.2.0 plain notes:\n{live_plain}"
    );
    for forbidden in ["mXSS", "0.0.2-alpha", "SVG use bombs", "###", "**", "<!--"] {
        assert!(
            !live_plain.contains(forbidden),
            "forbidden jargon {forbidden:?} in live 0.2.0 plain notes:\n{live_plain}"
        );
    }
    assert!(live_md.starts_with("### Highlights\n"), "{live_md}");
    assert!(live_md.contains("Settings → General"), "{live_md}");
}

fn workspace_schema_version() -> i32 {
    let schema_rs = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../pigeon-store/src/schema.rs"),
    )
    .expect("read schema.rs");
    schema_rs
        .lines()
        .find_map(|line| {
            line.strip_prefix("pub const SCHEMA_VERSION: i32 = ")?
                .strip_suffix(';')?
                .parse::<i32>()
                .ok()
        })
        .expect("SCHEMA_VERSION constant")
}

fn workspace_stable_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("workspace version")
}

fn synthetic_elf_binary(version: &Version, max_schema_version: i32) -> Vec<u8> {
    let mut bytes = b"\x7fELF\x02\x01\x01\x00synthetic-linux-pigeon".to_vec();
    bytes.extend_from_slice(&format_embedded_release_metadata(
        version,
        max_schema_version,
    ));
    bytes
}

fn synthetic_pe_binary(version: &Version, max_schema_version: i32) -> Vec<u8> {
    let mut bytes = b"MZ\x90\x00synthetic-windows-pigeon".to_vec();
    bytes.extend_from_slice(&format_embedded_release_metadata(
        version,
        max_schema_version,
    ));
    bytes
}

#[test]
fn linux_and_windows_packaging_scripts_build_verified_archives_and_reject_mismatches() {
    let dir = TempDir::new().expect("dir");
    let version = workspace_stable_version();
    let schema = workspace_schema_version();
    let out_dir = dir.path().join("out");

    let linux_bin = dir.path().join("pigeon");
    fs::write(&linux_bin, synthetic_elf_binary(&version, schema)).expect("write linux bin");
    succeed(
        Command::new("bash")
            .arg(PACKAGE_LINUX_RELEASE)
            .env("PIGEON_RELEASE_CHANNEL", "stable")
            .env("PIGEON_TARGET", "linux-x86_64")
            .env("PIGEON_PREBUILT_BIN", &linux_bin)
            .env("PIGEON_UPDATE_DIR", &out_dir)
            .env("PIGEON_SKIP_VERIFY_EXEC", "1")
            .output()
            .expect("package-linux-release.sh"),
    );

    let linux_archive = out_dir.join(format!("Pigeon-{version}-linux-x86_64.tar.gz"));
    let linux_bytes = fs::read(&linux_archive).expect("read linux archive");
    assert!(
        linux_bytes.starts_with(&[0x1f, 0x8b]),
        "linux archive must be gzip"
    );
    let tar_listing = succeed(
        Command::new("tar")
            .args(["-tzf"])
            .arg(&linux_archive)
            .output()
            .expect("tar -tzf"),
    );
    for expected in [
        format!("Pigeon-{version}-linux-x86_64/pigeon"),
        format!("Pigeon-{version}-linux-x86_64/Pigeon.desktop"),
        format!("Pigeon-{version}-linux-x86_64/pigeon.svg"),
        format!("Pigeon-{version}-linux-x86_64/LICENSE"),
        format!("Pigeon-{version}-linux-x86_64/THIRD_PARTY_NOTICES.md"),
    ] {
        assert!(
            tar_listing.lines().any(|line| line == expected),
            "missing {expected} in:\n{tar_listing}"
        );
    }

    let bad_linux_bin = dir.path().join("pigeon-bad");
    fs::write(
        &bad_linux_bin,
        synthetic_elf_binary(&Version::parse("9.9.9").expect("v"), schema),
    )
    .expect("write bad linux bin");
    let linux_err = fail(
        Command::new("bash")
            .arg(PACKAGE_LINUX_RELEASE)
            .env("PIGEON_RELEASE_CHANNEL", "stable")
            .env("PIGEON_TARGET", "linux-x86_64")
            .env("PIGEON_PREBUILT_BIN", &bad_linux_bin)
            .env("PIGEON_UPDATE_DIR", &out_dir)
            .env("PIGEON_SKIP_VERIFY_EXEC", "1")
            .output()
            .expect("package-linux-release.sh bad"),
    );
    assert!(
        linux_err.contains("missing embedded release metadata"),
        "{linux_err}"
    );

    let win_bin = dir.path().join("pigeon.exe");
    fs::write(&win_bin, synthetic_pe_binary(&version, schema)).expect("write win bin");
    succeed(
        Command::new("bash")
            .arg(PACKAGE_WINDOWS_RELEASE)
            .env("PIGEON_RELEASE_CHANNEL", "stable")
            .env("PIGEON_TARGET", "windows-x86_64")
            .env("PIGEON_PREBUILT_BIN", &win_bin)
            .env("PIGEON_UPDATE_DIR", &out_dir)
            .env("PIGEON_SKIP_VERIFY_EXEC", "1")
            .output()
            .expect("package-windows-release.sh"),
    );

    let win_archive = out_dir.join(format!("Pigeon-{version}-windows-x86_64.zip"));
    let win_bytes = fs::read(&win_archive).expect("read win archive");
    assert!(
        win_bytes.starts_with(b"PK\x03\x04"),
        "windows archive must be PKZIP"
    );
    let zip_listing = succeed(
        Command::new("python3")
            .args([
                "-c",
                "import sys, zipfile; print('\\n'.join(zipfile.ZipFile(sys.argv[1]).namelist()))",
            ])
            .arg(&win_archive)
            .output()
            .expect("inspect zip"),
    );
    for expected in [
        format!("Pigeon-{version}-windows-x86_64/pigeon.exe"),
        format!("Pigeon-{version}-windows-x86_64/LICENSE"),
        format!("Pigeon-{version}-windows-x86_64/THIRD_PARTY_NOTICES.md"),
    ] {
        assert!(
            zip_listing.lines().any(|line| line == expected),
            "missing {expected} in:\n{zip_listing}"
        );
    }

    let non_pe = dir.path().join("not-pe.exe");
    fs::write(&non_pe, synthetic_elf_binary(&version, schema)).expect("write non-pe");
    let win_err = fail(
        Command::new("bash")
            .arg(PACKAGE_WINDOWS_RELEASE)
            .env("PIGEON_RELEASE_CHANNEL", "stable")
            .env("PIGEON_TARGET", "windows-x86_64")
            .env("PIGEON_PREBUILT_BIN", &non_pe)
            .env("PIGEON_UPDATE_DIR", &out_dir)
            .env("PIGEON_SKIP_VERIFY_EXEC", "1")
            .output()
            .expect("package-windows-release.sh non-pe"),
    );
    assert!(win_err.contains("not a Windows PE executable"), "{win_err}");
}

#[cfg(target_os = "macos")]
#[test]
fn package_update_release_merges_linux_and_windows_extra_artifacts_into_latest_json() {
    let release = Release::new();
    let version = workspace_stable_version();
    let schema = workspace_schema_version();
    let macos_target = if cfg!(target_arch = "aarch64") {
        "macos-aarch64"
    } else {
        "macos-x86_64"
    };

    let stage_dir = release.folder.path().join("platform-stage");
    let linux_bin = release.folder.path().join("pigeon");
    let win_bin = release.folder.path().join("pigeon.exe");
    fs::write(&linux_bin, synthetic_elf_binary(&version, schema)).expect("linux bin");
    fs::write(&win_bin, synthetic_pe_binary(&version, schema)).expect("win bin");

    succeed(
        Command::new("bash")
            .arg(PACKAGE_LINUX_RELEASE)
            .env("PIGEON_RELEASE_CHANNEL", "stable")
            .env("PIGEON_TARGET", "linux-x86_64")
            .env("PIGEON_PREBUILT_BIN", &linux_bin)
            .env("PIGEON_UPDATE_DIR", &stage_dir)
            .env("PIGEON_SKIP_VERIFY_EXEC", "1")
            .output()
            .expect("linux pkg"),
    );
    succeed(
        Command::new("bash")
            .arg(PACKAGE_WINDOWS_RELEASE)
            .env("PIGEON_RELEASE_CHANNEL", "stable")
            .env("PIGEON_TARGET", "windows-x86_64")
            .env("PIGEON_PREBUILT_BIN", &win_bin)
            .env("PIGEON_UPDATE_DIR", &stage_dir)
            .env("PIGEON_SKIP_VERIFY_EXEC", "1")
            .output()
            .expect("win pkg"),
    );

    let app = release.folder.path().join("Pigeon.app");
    let macos_dir = app.join("Contents/MacOS");
    fs::create_dir_all(&macos_dir).expect("app dirs");
    fs::write(macos_dir.join("pigeon"), "#!/bin/sh\necho Pigeon\n").expect("mac binary");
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
  <key>PigeonMaxSchemaVersion</key><integer>{schema}</integer>
  <key>PigeonUpdaterPublicKey</key><string>{}</string>
</dict>
</plist>
"#,
        release.public_key
    );
    fs::write(app.join("Contents/Info.plist"), plist).expect("plist");

    let linux_archive = stage_dir.join(format!("Pigeon-{version}-linux-x86_64.tar.gz"));
    let win_archive = stage_dir.join(format!("Pigeon-{version}-windows-x86_64.zip"));
    let extra = format!(
        "linux-x86_64={}\nwindows-x86_64={}\n",
        linux_archive.display(),
        win_archive.display()
    );
    let update_dir = release.folder.path().join("out");

    succeed(
        Command::new("/bin/bash")
            .arg(PACKAGE_UPDATE_RELEASE)
            .env("PIGEON_APP_BUNDLE", &app)
            .env("PIGEON_RELEASE_SIGNER", SIGNER)
            .env("PIGEON_UPDATE_DIR", &update_dir)
            .env("PIGEON_UPDATER_SIGNING_KEY_FILE", &release.key_file)
            .env("PIGEON_UPDATER_PUBKEY", &release.public_key)
            .env("PIGEON_CODESIGN_IDENTITY", "-")
            .env("PIGEON_RELEASE_CHANNEL", "stable")
            .env("PIGEON_EXTRA_ARTIFACTS", &extra)
            .env_remove("APPLE_NOTARY_KEY_P8")
            .env_remove("APPLE_NOTARY_KEY_PATH")
            .env_remove("APPLE_NOTARY_KEY_ID")
            .env_remove("APPLE_NOTARY_ISSUER_ID")
            .env_remove("APPLE_ID")
            .env_remove("APPLE_TEAM_ID")
            .env_remove("APPLE_APP_SPECIFIC_PASSWORD")
            .output()
            .expect("package-update-release.sh"),
    );

    let manifest =
        UpdateManifest::parse(&fs::read(update_dir.join("latest.json")).expect("latest.json"))
            .expect("manifest");
    let pubkey: UpdatePublicKey = release.public_key.parse().expect("pubkey");
    assert_eq!(manifest.version, version);
    assert_eq!(manifest.max_schema_version, schema);
    assert_eq!(manifest.artifacts.len(), 3);

    for (target_name, filename) in [
        (macos_target, format!("Pigeon-{version}-{macos_target}.zip")),
        (
            "linux-x86_64",
            format!("Pigeon-{version}-linux-x86_64.tar.gz"),
        ),
        (
            "windows-x86_64",
            format!("Pigeon-{version}-windows-x86_64.zip"),
        ),
    ] {
        assert!(update_dir.join(&filename).is_file(), "missing {filename}");
        let artifact = manifest.artifacts.get(target_name).expect(target_name);
        assert!(
            artifact
                .url
                .ends_with(&format!("/releases/download/v{version}/{filename}")),
            "unexpected url for {target_name}: {}",
            artifact.url
        );
        let target: UpdateTarget = target_name.parse().expect("target");
        let sha = artifact.sha256.parse().expect("sha256");
        let payload = signing_payload(&version, target, sha, artifact.size_bytes);
        pubkey
            .verify(&payload, &artifact.ed25519_signature)
            .expect("valid artifact signature");
        assert_eq!(artifact.max_schema_version, Some(schema));
        let schema_sig = artifact
            .max_schema_signature
            .as_deref()
            .expect("max_schema_signature");
        let schema_payload =
            schema_signing_payload(&version, target, sha, artifact.size_bytes, schema);
        pubkey
            .verify(&schema_payload, schema_sig)
            .expect("valid schema signature");
    }

    let mismatched = stage_dir.join("Pigeon-9.9.9-linux-x86_64.tar.gz");
    fs::write(&mismatched, b"wrong-version").expect("wrong version");
    let err = fail(
        Command::new("/bin/bash")
            .arg(PACKAGE_UPDATE_RELEASE)
            .env("PIGEON_APP_BUNDLE", &app)
            .env("PIGEON_RELEASE_SIGNER", SIGNER)
            .env("PIGEON_UPDATE_DIR", &update_dir)
            .env("PIGEON_UPDATER_SIGNING_KEY_FILE", &release.key_file)
            .env("PIGEON_UPDATER_PUBKEY", &release.public_key)
            .env("PIGEON_CODESIGN_IDENTITY", "-")
            .env("PIGEON_RELEASE_CHANNEL", "stable")
            .env(
                "PIGEON_EXTRA_ARTIFACTS",
                format!("linux-x86_64={}", mismatched.display()),
            )
            .env_remove("APPLE_NOTARY_KEY_P8")
            .env_remove("APPLE_NOTARY_KEY_PATH")
            .env_remove("APPLE_NOTARY_KEY_ID")
            .env_remove("APPLE_NOTARY_ISSUER_ID")
            .env_remove("APPLE_ID")
            .env_remove("APPLE_TEAM_ID")
            .env_remove("APPLE_APP_SPECIFIC_PASSWORD")
            .output()
            .expect("package-update-release.sh mismatch"),
    );
    assert!(err.contains("does not match expected prefix"), "{err}");
}

#[test]
fn publish_alpha_uploads_linux_and_windows_assets_and_prunes_legacy_tarballs() {
    let published = AlphaRelease::with_version("0.3.1-alpha.9");
    let feed_assets = published.state.path().join("releases/alpha/assets");
    fs::write(
        feed_assets.join("Pigeon-0.3.1-alpha.8-linux-x86_64.tar.gz"),
        "legacy-tar",
    )
    .expect("legacy tar");
    fs::write(
        feed_assets.join("Pigeon-0.3.1-alpha.8-windows-x86_64.zip"),
        "legacy-win-zip",
    )
    .expect("legacy win zip");

    let build = Release::new();
    let version = "0.3.1-alpha.10";
    let mac_dmg = format!("Pigeon-{version}-macos-aarch64.dmg");
    let mac_zip = format!("Pigeon-{version}-macos-aarch64.zip");
    let linux_tar = format!("Pigeon-{version}-linux-x86_64.tar.gz");
    let win_zip = format!("Pigeon-{version}-windows-x86_64.zip");
    fs::write(build.folder.path().join(&mac_dmg), "mac-dmg").expect("mac dmg");
    fs::write(build.folder.path().join(&mac_zip), "mac-zip").expect("mac zip");
    fs::write(build.folder.path().join(&linux_tar), "linux-tar").expect("linux tar");
    fs::write(build.folder.path().join(&win_zip), "win-zip").expect("win zip");

    for (target, file) in [
        ("macos-aarch64", &mac_zip),
        ("linux-x86_64", &linux_tar),
        ("windows-x86_64", &win_zip),
    ] {
        succeed(
            Command::new(SIGNER)
                .current_dir(build.folder.path())
                .args(["sign", "--archive", file, "--key"])
                .arg(&build.key_file)
                .args(["--version", version, "--target", target])
                .args([
                    "--url",
                    &format!(
                        "https://github.com/owner/pigeon/releases/download/alpha-{version}/{file}"
                    ),
                ])
                .args(["--max-schema-version", "5"])
                .output()
                .expect("sign"),
        );
    }

    let path = std::env::var("PATH").expect("PATH");
    succeed(
        Command::new("bash")
            .arg(PUBLISH_ALPHA)
            .env(
                "PATH",
                format!("{}:{path}", published.state.path().display()),
            )
            .env("STATE", published.state.path())
            .env("GH_REPO", "owner/pigeon")
            .env("PIGEON_RELEASE_COMMIT", "abc123")
            .env("PIGEON_UPDATE_DIR", build.folder.path())
            .env("PIGEON_RELEASE_SIGNER", SIGNER)
            .output()
            .expect("publish-alpha-release.sh"),
    );

    assert_eq!(
        published.assets_for("alpha-0.3.1-alpha.10"),
        [
            linux_tar.as_str(),
            mac_dmg.as_str(),
            mac_zip.as_str(),
            win_zip.as_str(),
        ]
    );
    assert_eq!(published.assets_for("alpha"), ["latest.json"]);

    // Removing a signed platform asset referenced by latest.json must fail before uploading.
    let broken = AlphaRelease::with_version("0.3.1-alpha.9");
    fs::remove_file(build.folder.path().join(&linux_tar)).expect("remove linux tar");
    let err = fail(
        Command::new("bash")
            .arg(PUBLISH_ALPHA)
            .env("PATH", format!("{}:{path}", broken.state.path().display()))
            .env("STATE", broken.state.path())
            .env("GH_REPO", "owner/pigeon")
            .env("PIGEON_RELEASE_COMMIT", "abc123")
            .env("PIGEON_UPDATE_DIR", build.folder.path())
            .env("PIGEON_RELEASE_SIGNER", SIGNER)
            .output()
            .expect("publish-alpha-release.sh missing asset"),
    );
    assert!(err.contains("missing from"), "{err}");
    assert_eq!(broken.changes(), [""; 0]);
}

#[test]
fn release_workflow_isolates_signing_secrets_from_multi_os_build_jobs() {
    for job_header in [
        "  verify:\n",
        "  verify-linux:\n",
        "  verify-windows:\n",
        "  build-macos:\n",
        "  build-signer:\n",
        "  build-linux:\n",
        "  build-windows:\n",
        "  release:\n",
    ] {
        assert!(
            RELEASE_WORKFLOW.contains(job_header),
            "missing job {job_header:?} in release.yml"
        );
    }

    assert!(
        !RELEASE_WORKFLOW.contains("ubuntu-latest"),
        "release.yml must pin ubuntu-24.04 instead of ubuntu-latest"
    );
    let ci_workflow = include_str!("../../../.github/workflows/ci.yml");
    assert!(
        !ci_workflow.contains("ubuntu-latest"),
        "ci.yml must pin ubuntu-24.04 instead of ubuntu-latest"
    );

    let build_start = RELEASE_WORKFLOW
        .find("  build-macos:\n")
        .expect("build-macos");
    let signer_start = RELEASE_WORKFLOW
        .find("  build-signer:\n")
        .expect("build-signer");
    let linux_start = RELEASE_WORKFLOW
        .find("  build-linux:\n")
        .expect("build-linux");
    let release_start = RELEASE_WORKFLOW.find("  release:\n").expect("release");

    let build_macos_job = &RELEASE_WORKFLOW[build_start..signer_start];
    assert!(
        !build_macos_job.contains("pigeon-release-signer"),
        "build-macos must not build or upload pigeon-release-signer"
    );

    let build_signer_job = &RELEASE_WORKFLOW[signer_start..linux_start];
    assert!(
        !build_signer_job.contains("environment: release")
            && !build_signer_job.contains("secrets."),
        "build-signer must run with zero secrets and no release environment"
    );

    let build_jobs = &RELEASE_WORKFLOW[build_start..release_start];
    for forbidden in [
        "PIGEON_UPDATER_SIGNING_KEY",
        "APPLE_CERTIFICATE",
        "APPLE_NOTARY",
        "APPLE_APP_SPECIFIC_PASSWORD",
        "PIGEON_CODESIGN_IDENTITY",
        "contents: write",
    ] {
        assert!(
            !build_jobs.contains(forbidden),
            "build jobs must never access {forbidden}"
        );
    }

    let release_job = &RELEASE_WORKFLOW[release_start..];
    assert!(
        !release_job.contains("cargo build"),
        "release signing/publishing job must never run cargo build"
    );
    let sign_start = release_job
        .find("- name: Sign, notarize, and package")
        .expect("sign step");
    let decide_start = release_job
        .find("- name: Decide if installed copies may get this build")
        .expect("decide step");
    let sign_step = &release_job[sign_start..decide_start];
    assert!(
        sign_step.contains("export PIGEON_SKIP_VERIFY_EXEC=1"),
        "privileged release signing step must set PIGEON_SKIP_VERIFY_EXEC=1"
    );
    assert!(
        !sign_step.contains("target/release/pigeon-release-signer"),
        "release signing step must use the isolated build-signer artifact, not build-macos"
    );
    assert!(
        !release_job.contains("--verify-bundle") && !release_job.contains("Contents/MacOS/pigeon"),
        "privileged release job must never execute built pigeon app binaries"
    );
    let stable_start = release_job
        .find("- name: Publish the Stable release")
        .expect("stable publish step");
    let alpha_start = release_job
        .find("- name: Publish the alpha release")
        .expect("alpha publish step");
    let stable_step = &release_job[stable_start..alpha_start];
    for expected in [
        "Pigeon-${TAG#v}-macos-aarch64.dmg",
        "Pigeon-${TAG#v}-macos-aarch64.zip",
        "Pigeon-${TAG#v}-linux-x86_64.tar.gz",
        "Pigeon-${TAG#v}-windows-x86_64.zip",
    ] {
        let asset_pos = stable_step
            .find(expected)
            .unwrap_or_else(|| panic!("missing {expected} in Stable publish step"));
        let manifest_pos = stable_step
            .find("target/release/update/latest.json")
            .expect("latest.json upload");
        assert!(
            asset_pos < manifest_pos,
            "{expected} must upload before latest.json"
        );
    }
}

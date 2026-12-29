#![allow(
    dead_code,
    reason = "each test binary uses its own part of this module"
)]

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use pigeon_core::app_identity::TRUSTED_BUNDLE_IDS;
use pigeon_updater::{
    AppBundle, ReleaseSigningKey, Sha256Digest, UNMARKED_MAX_SCHEMA_VERSION, UpdateTarget, Updater,
    UpdaterConfig, signing_payload,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

pub const BUNDLE_ID: &str = "me.mingeon.pigeon";

/// No test can sign with a certificate from Apple. This stand-in runs the real `codesign`, but
/// treats an ad-hoc seal over `apple-team` as a signature by the Apple team that the file names.
const CODESIGN_WITH_APPLE_TEAMS: &str = r#"#!/bin/sh
for app in "$@"; do :; done
team="$(cat "$app/Contents/Resources/apple-team" 2>/dev/null)"
[ -n "$team" ] || exec /usr/bin/codesign "$@"
case "$1 $2" in
"-dv "*)
    /usr/bin/codesign "$@" 2>&1 | sed \
        -e "s/^Signature=adhoc$/Signature size=8971/" \
        -e "s/^TeamIdentifier=.*/TeamIdentifier=$team/" >&2
    ;;
"--verify -R")
    case "$3" in
    "=anchor apple generic") ;;
    "=anchor apple generic and certificate leaf[subject.OU] = \"$team\"") ;;
    *)
        echo "test-requirement: code failed to satisfy specified code requirement(s)" >&2
        exit 3
        ;;
    esac
    ;;
*) exec /usr/bin/codesign "$@" ;;
esac
"#;

pub fn run(program: &str, args: &[&str]) {
    let output = Command::new(program).args(args).output().expect(program);
    assert!(
        output.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn text(path: &Path) -> &str {
    path.to_str().expect("UTF-8 path")
}

/// Builds an unsigned `Pigeon.app` whose program is a script that names its version.
pub fn build_app(folder: &Path, version: &str) -> PathBuf {
    let app = folder.join("Pigeon.app");
    let program = app.join("Contents/MacOS/pigeon");
    fs::create_dir_all(program.parent().expect("MacOS folder")).expect("create app");
    fs::create_dir_all(app.join("Contents/Resources")).expect("create Resources");
    fs::write(app.join("Contents/Resources/notes.txt"), version).expect("write resource");
    #[cfg(unix)]
    symlink("notes.txt", app.join("Contents/Resources/latest.txt")).expect("link inside the app");
    fs::write(&program, format!("#!/bin/sh\necho {version}\n")).expect("write program");
    #[cfg(unix)]
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("chmod");
    fs::write(
        app.join("Contents/Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>pigeon</string>
<key>CFBundleIdentifier</key><string>{BUNDLE_ID}</string>
<key>CFBundleShortVersionString</key><string>{version}</string>
</dict></plist>"#
        ),
    )
    .expect("write Info.plist");
    app
}

pub fn set_max_schema_version(app: &Path, max_schema_version: i32) {
    run(
        "/usr/bin/plutil",
        &[
            "-insert",
            "PigeonMaxSchemaVersion",
            "-integer",
            &max_schema_version.to_string(),
            text(&app.join("Contents/Info.plist")),
        ],
    );
}

pub fn sign_app(app: &Path, identifier: &str) {
    run(
        "/usr/bin/codesign",
        &["-s", "-", "--force", "--identifier", identifier, text(app)],
    );
}

pub fn sign_app_as_team(app: &Path, identifier: &str, team_id: &str) {
    fs::write(app.join("Contents/Resources/apple-team"), team_id).expect("write team");
    sign_app(app, identifier);
}

/// Signs ad-hoc, but claims `team_id` in the signature.
pub fn sign_app_with_forged_team(app: &Path, team_id: &str) {
    run(
        "/usr/bin/codesign",
        &[
            "-s",
            "-",
            "--force",
            "--team-identifier",
            team_id,
            text(app),
        ],
    );
}

pub fn zip_app(app: &Path) -> Vec<u8> {
    let archive = app.with_extension("zip");
    run(
        "/usr/bin/ditto",
        &[
            "-c",
            "-k",
            "--sequesterRsrc",
            "--keepParent",
            text(app),
            text(&archive),
        ],
    );
    fs::read(archive).expect("read archive")
}

/// The archive of a complete, ad-hoc signed release.
pub fn release_archive(version: &str) -> Vec<u8> {
    let folder = TempDir::new().expect("release folder");
    let app = build_app(folder.path(), version);
    sign_app(&app, BUNDLE_ID);
    zip_app(&app)
}

pub fn sha256(bytes: &[u8]) -> Sha256Digest {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    Sha256Digest::finish(hasher)
}

/// An installed Pigeon, a release server with a Stable and an Alpha feed, and the key its releases are signed with.
pub struct Fixture {
    pub applications: TempDir,
    pub installed: PathBuf,
    pub server: MockServer,
    pub key: ReleaseSigningKey,
    original_version: String,
    tools: TempDir,
}

impl Fixture {
    pub async fn new() -> Self {
        Self::with_installed("1.0.0").await
    }

    pub async fn with_installed(version: &str) -> Self {
        let applications = TempDir::new().expect("applications folder");
        let installed = build_app(applications.path(), version);
        sign_app(&installed, BUNDLE_ID);
        let tools = TempDir::new().expect("tools folder");
        let codesign = tools.path().join("codesign");
        fs::write(&codesign, CODESIGN_WITH_APPLE_TEAMS).expect("write codesign");
        #[cfg(unix)]
        fs::set_permissions(&codesign, fs::Permissions::from_mode(0o755)).expect("chmod");
        Self {
            applications,
            installed,
            server: MockServer::start().await,
            key: ReleaseSigningKey::generate().expect("signing key"),
            original_version: version.to_string(),
            tools,
        }
    }

    pub fn bundle(&self) -> AppBundle {
        AppBundle::containing(&self.installed.join("Contents/MacOS/pigeon")).expect("bundle")
    }

    pub fn config(&self) -> UpdaterConfig {
        UpdaterConfig {
            stable_feed_url: format!("{}/latest.json", self.server.uri()),
            alpha_feed_url: format!("{}/alpha/latest.json", self.server.uri()),
            public_key: self.key.public_key().expect("public key"),
            current_version: self.original_version.parse().expect("version"),
            mailbox_schema_version: UNMARKED_MAX_SCHEMA_VERSION,
            trusted_bundle_ids: TRUSTED_BUNDLE_IDS.iter().map(ToString::to_string).collect(),
            pinned_team_ids: Vec::new(),
            codesign: self.tools.path().join("codesign"),
            allow_http_loopback: true,
        }
    }

    pub fn updater(&self) -> Updater {
        Updater::new(self.config(), self.bundle()).expect("updater")
    }

    /// A manifest whose signature matches `archive`.
    pub fn manifest(&self, version: &str, archive: &[u8]) -> Value {
        let target = UpdateTarget::for_this_build()[0];
        let sha256 = sha256(archive);
        let size_bytes = archive.len() as u64;
        let payload = signing_payload(
            &version.parse().expect("version"),
            target,
            sha256,
            size_bytes,
        );
        json!({
            "version": version,
            "pub_date": "2026-12-24T09:00:00Z",
            "notes": "Faster sync.",
            "artifacts": {
                target.name(): {
                    "url": format!("{}/Pigeon.zip", self.server.uri()),
                    "sha256": sha256.to_string(),
                    "size_bytes": size_bytes,
                    "ed25519_signature": self.key.sign(&payload),
                }
            }
        })
    }

    pub async fn serve_manifest(&self, manifest: &Value) {
        self.serve(
            "/latest.json",
            ResponseTemplate::new(200).set_body_json(manifest),
        )
        .await;
    }

    pub async fn serve_alpha_manifest(&self, manifest: &Value) {
        self.serve(
            "/alpha/latest.json",
            ResponseTemplate::new(200).set_body_json(manifest),
        )
        .await;
    }

    pub async fn serve_archive(&self, archive: &[u8]) {
        self.serve(
            "/Pigeon.zip",
            ResponseTemplate::new(200).set_body_bytes(archive),
        )
        .await;
    }

    pub async fn serve(&self, at: &str, response: ResponseTemplate) {
        Mock::given(path(at))
            .respond_with(response)
            .mount(&self.server)
            .await;
    }

    pub async fn publish(&self, version: &str, archive: &[u8]) {
        self.serve_manifest(&self.manifest(version, archive)).await;
        self.serve_archive(archive).await;
    }

    pub fn installed_version(&self) -> String {
        let program = self.installed.join("Contents/MacOS/pigeon");
        let output = Command::new(program).output().expect("run installed app");
        String::from_utf8(output.stdout)
            .expect("UTF-8")
            .trim()
            .to_string()
    }

    /// Everything next to the installed app, hidden files included.
    pub fn application_folder_entries(&self) -> Vec<String> {
        fs::read_dir(self.applications.path())
            .expect("list applications")
            .map(|entry| {
                let name = entry.expect("entry").file_name();
                name.into_string().expect("UTF-8 name")
            })
            .collect()
    }

    pub fn assert_untouched(&self) {
        assert_eq!(self.installed_version(), self.original_version);
        assert_eq!(self.application_folder_entries(), ["Pigeon.app"]);
    }
}

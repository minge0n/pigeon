#!/usr/bin/env bash
#
# Builds, signs and checks target/release/bundle/Pigeon.app. Every variable is optional:
#   PIGEON_RELEASE_CHANNEL    stable (default) or alpha. scripts/release-version.sh turns it into the
#                             version of the app.
#   PIGEON_BUNDLE_ID          CFBundleIdentifier, data folder and Keychain service.
#                             Default: DEFAULT_BUNDLE_ID in crates/pigeon-core/src/app_identity.rs
#   PIGEON_CODESIGN_IDENTITY  Certificate name or SHA-1, or "-" for an ad-hoc signature.
#                             CODESIGN_IDENTITY also works. Default: the first "Developer ID
#                             Application" certificate in the Keychain, else the first "Apple
#                             Development" one.
#   PIGEON_ALLOW_ADHOC_SIGN   1 signs ad-hoc when the Keychain has neither certificate.
#   PIGEON_HARDENED_RUNTIME   1 signs with the hardened runtime and a timestamp, which Apple
#                             requires for notarization. Always on for Developer ID Application.
#   PIGEON_UPDATE_FEED_URL    https address of the Stable latest.json. Default: the latest GitHub
#                             release.
#   PIGEON_ALPHA_UPDATE_FEED_URL  https address of the Alpha latest.json. Default: the GitHub release
#                             with the tag alpha.
#   PIGEON_UPDATER_PUBKEY     Ed25519 public key that signs updates for this app.
#                             Default: DEFAULT_UPDATER_PUBLIC_KEY in crates/pigeon-updater/src/updater.rs
#   PIGEON_TRUSTED_TEAM_IDS   Apple team IDs, separated by commas. When set, only these teams may
#                             sign later updates. Default: any Apple team, because the Ed25519 key
#                             authorizes updates.
#   PIGEON_PREBUILT_BIN       Path to a prebuilt pigeon binary (skips cargo build for post-Cargo signing).
#   PIGEON_SKIP_VERIFY_EXEC   Set to 1 to skip running --verify-bundle on the signed app binary.
#   PIGEON_GOOGLE_CLIENT_ID               Optional Google Desktop OAuth client ID (compiled in only; never written to Info.plist).
#   PIGEON_GOOGLE_CLIENT_SECRET           Optional Google Desktop OAuth client secret (compiled in only; never written to Info.plist).
#   PIGEON_GOOGLE_CALENDAR_CLIENT_ID      Optional fallback Google Desktop OAuth client ID (compiled in only; never written to Info.plist).
#   PIGEON_GOOGLE_CALENDAR_CLIENT_SECRET  Optional fallback Google Desktop OAuth client secret (compiled in only; never written to Info.plist).
#   PIGEON_MICROSOFT_CLIENT_ID            Optional Microsoft Entra ID Desktop public client ID (compiled in only; never written to Info.plist).
#   PIGEON_MICROSOFT_CLIENT_SECRET        Optional Microsoft OAuth client secret when explicitly configured (compiled in only; never written to Info.plist).
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

APP_NAME="Pigeon"
BIN_NAME="pigeon"
rust_constant() {
    sed -nE "s/^pub const $1: &str = \"([^\"]+)\";\$/\\1/p" "$2"
}
DEFAULT_BUNDLE_ID="$(rust_constant DEFAULT_BUNDLE_ID crates/pigeon-core/src/app_identity.rs)"
DEFAULT_UPDATER_PUBLIC_KEY="$(rust_constant DEFAULT_UPDATER_PUBLIC_KEY crates/pigeon-updater/src/updater.rs)"
BUNDLE_ID="${PIGEON_BUNDLE_ID:-$DEFAULT_BUNDLE_ID}"
UPDATE_FEED_URL="${PIGEON_UPDATE_FEED_URL:-https://github.com/minge0n/pigeon/releases/latest/download/latest.json}"
ALPHA_UPDATE_FEED_URL="${PIGEON_ALPHA_UPDATE_FEED_URL:-https://github.com/minge0n/pigeon/releases/download/alpha/latest.json}"
UPDATER_PUBKEY="${PIGEON_UPDATER_PUBKEY:-$DEFAULT_UPDATER_PUBLIC_KEY}"
TRUSTED_TEAM_IDS="${PIGEON_TRUSTED_TEAM_IDS:-}"
GOOGLE_CLIENT_ID="${PIGEON_GOOGLE_CLIENT_ID:-}"
GOOGLE_CLIENT_SECRET="${PIGEON_GOOGLE_CLIENT_SECRET:-}"
GOOGLE_CALENDAR_CLIENT_ID="${PIGEON_GOOGLE_CALENDAR_CLIENT_ID:-}"
GOOGLE_CALENDAR_CLIENT_SECRET="${PIGEON_GOOGLE_CALENDAR_CLIENT_SECRET:-}"
MICROSOFT_CLIENT_ID="${PIGEON_MICROSOFT_CLIENT_ID:-}"
MICROSOFT_CLIENT_SECRET="${PIGEON_MICROSOFT_CLIENT_SECRET:-}"
BUNDLE_DIR="$ROOT_DIR/target/release/bundle/${APP_NAME}.app"
CONTENTS_DIR="$BUNDLE_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"
PLIST="$CONTENTS_DIR/Info.plist"
PLIST_SRC="$ROOT_DIR/bundle/Info.plist"
ICON_SRC="$ROOT_DIR/bundle/AppIcon.icns"
RELEASE_BIN="$ROOT_DIR/target/release/${BIN_NAME}"

fail() {
    echo "ERROR: $*" >&2
    exit 1
}

[[ "$BUNDLE_ID" =~ ^[A-Za-z0-9.-]+$ ]] || fail "Invalid bundle identifier: '$BUNDLE_ID'"
[[ "$UPDATE_FEED_URL" == https://* ]] || fail "PIGEON_UPDATE_FEED_URL must use https: $UPDATE_FEED_URL"
[[ "$ALPHA_UPDATE_FEED_URL" == https://* ]] ||
    fail "PIGEON_ALPHA_UPDATE_FEED_URL must use https: $ALPHA_UPDATE_FEED_URL"
[[ -n "$UPDATER_PUBKEY" ]] || fail "No DEFAULT_UPDATER_PUBLIC_KEY in crates/pigeon-updater/src/updater.rs"
MAX_SCHEMA_VERSION="$(sed -nE 's/^pub const SCHEMA_VERSION: i32 = ([0-9]+);$/\1/p' crates/pigeon-store/src/schema.rs)"
[[ -n "$MAX_SCHEMA_VERSION" ]] || fail "No SCHEMA_VERSION in crates/pigeon-store/src/schema.rs"
[[ "$TRUSTED_TEAM_IDS" =~ ^([A-Z0-9]{10}(,[A-Z0-9]{10})*)?$ ]] ||
    fail "PIGEON_TRUSTED_TEAM_IDS must list 10-character team IDs, separated by commas"

# Prints the SHA-1 of the first certificate of a class, such as "Apple Development".
find_certificate() {
    awk -v class="\"$1:" 'index($0, class) { print $2; exit }' <<< "$CERTIFICATES"
}

choose_signing_identity() {
    local chosen="${PIGEON_CODESIGN_IDENTITY:-${CODESIGN_IDENTITY:-}}"
    chosen="${chosen:-$(find_certificate "Developer ID Application")}"
    chosen="${chosen:-$(find_certificate "Apple Development")}"
    if [[ -z "$chosen" && "${PIGEON_ALLOW_ADHOC_SIGN:-}" == 1 ]]; then
        chosen="-"
    fi
    [[ -n "$chosen" ]] ||
        fail "No Apple signing certificate found. Set PIGEON_CODESIGN_IDENTITY, or PIGEON_ALLOW_ADHOC_SIGN=1 for a build that runs only on this Mac."
    echo "$chosen"
}

is_developer_id() {
    [[ "$1" != "-" ]] || return 1
    [[ "$1" == "Developer ID Application:"* ]] ||
        grep -qF '"Developer ID Application:' < <(grep -F -- "$1" <<< "$CERTIFICATES")
}

CERTIFICATES="$(security find-identity -v -p codesigning 2>/dev/null || true)"
IDENTITY="$(choose_signing_identity)"
VERSION="$("$ROOT_DIR/scripts/release-version.sh" "${PIGEON_RELEASE_CHANNEL:-stable}")"

if [[ -n "${PIGEON_PREBUILT_BIN:-}" ]]; then
    [[ -x "$PIGEON_PREBUILT_BIN" ]] || fail "PIGEON_PREBUILT_BIN not found or not executable: $PIGEON_PREBUILT_BIN"
    RELEASE_BIN="$PIGEON_PREBUILT_BIN"
    echo "==> Using prebuilt release binary (${RELEASE_BIN})..."
else
    echo "==> Building release binary (${BIN_NAME} ${VERSION}, ${BUNDLE_ID})..."
    CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
    REMAP_RUSTFLAGS="--remap-path-prefix=${HOME}=/build/home --remap-path-prefix=${CARGO_HOME_DIR}=/build/cargo --remap-path-prefix=${ROOT_DIR}=/build/pigeon"
    COMBINED_RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }${REMAP_RUSTFLAGS}"
    REMAP_CFLAGS="-ffile-prefix-map=${HOME}=/build/home -ffile-prefix-map=${CARGO_HOME_DIR}=/build/cargo -ffile-prefix-map=${ROOT_DIR}=/build/pigeon"
    COMBINED_CFLAGS="${CFLAGS:+${CFLAGS} }${REMAP_CFLAGS}"
    BUILD_ENV=(
        "PIGEON_BUNDLE_ID=$BUNDLE_ID"
        "PIGEON_BUILD_VERSION=$VERSION"
        "RUSTFLAGS=$COMBINED_RUSTFLAGS"
        "CFLAGS=$COMBINED_CFLAGS"
    )
    if [[ -n "$GOOGLE_CLIENT_ID" ]]; then
        BUILD_ENV+=("PIGEON_GOOGLE_CLIENT_ID=$GOOGLE_CLIENT_ID")
    fi
    if [[ -n "$GOOGLE_CLIENT_SECRET" ]]; then
        BUILD_ENV+=("PIGEON_GOOGLE_CLIENT_SECRET=$GOOGLE_CLIENT_SECRET")
    fi
    if [[ -n "$GOOGLE_CALENDAR_CLIENT_ID" ]]; then
        BUILD_ENV+=("PIGEON_GOOGLE_CALENDAR_CLIENT_ID=$GOOGLE_CALENDAR_CLIENT_ID")
    fi
    if [[ -n "$GOOGLE_CALENDAR_CLIENT_SECRET" ]]; then
        BUILD_ENV+=("PIGEON_GOOGLE_CALENDAR_CLIENT_SECRET=$GOOGLE_CALENDAR_CLIENT_SECRET")
    fi
    if [[ -n "$MICROSOFT_CLIENT_ID" ]]; then
        BUILD_ENV+=("PIGEON_MICROSOFT_CLIENT_ID=$MICROSOFT_CLIENT_ID")
    fi
    if [[ -n "$MICROSOFT_CLIENT_SECRET" ]]; then
        BUILD_ENV+=("PIGEON_MICROSOFT_CLIENT_SECRET=$MICROSOFT_CLIENT_SECRET")
    fi
    env "${BUILD_ENV[@]}" cargo build --release --locked --bin "$BIN_NAME"
fi

[[ -x "$RELEASE_BIN" ]] || fail "Expected release binary not found at $RELEASE_BIN"

echo "==> Assembling ${BUNDLE_DIR}..."
rm -rf "$BUNDLE_DIR"
mkdir -p "$MACOS_DIR" "$RESOURCES_DIR"
cp "$PLIST_SRC" "$PLIST"
set_plist_string() {
    plutil -replace "$1" -string "$2" "$PLIST"
}
set_plist_string CFBundleIdentifier "$BUNDLE_ID"
set_plist_string CFBundleURLTypes.0.CFBundleURLName "${BUNDLE_ID}.mailto"
set_plist_string CFBundleShortVersionString "$VERSION"
set_plist_string CFBundleVersion "$VERSION"
set_plist_string PigeonUpdateFeedURL "$UPDATE_FEED_URL"
set_plist_string PigeonAlphaUpdateFeedURL "$ALPHA_UPDATE_FEED_URL"
plutil -replace PigeonMaxSchemaVersion -integer "$MAX_SCHEMA_VERSION" "$PLIST"
set_plist_string PigeonUpdaterPublicKey "$UPDATER_PUBKEY"
if [[ -n "$TRUSTED_TEAM_IDS" ]]; then
    plutil -replace PigeonTrustedTeamIDs -json "[\"${TRUSTED_TEAM_IDS//,/\",\"}\"]" "$PLIST"
fi
if [[ ! -f "$ICON_SRC" ]]; then
    swift "$ROOT_DIR/scripts/generate-macos-icon.swift"
fi
cp "$ICON_SRC" "$RESOURCES_DIR/AppIcon.icns"
cp "$ROOT_DIR/LICENSE" "$ROOT_DIR/THIRD_PARTY_NOTICES.md" "$RESOURCES_DIR/"
cp "$RELEASE_BIN" "$MACOS_DIR/$BIN_NAME"
chmod +x "$MACOS_DIR/$BIN_NAME"
printf 'APPL????' > "$CONTENTS_DIR/PkgInfo"

echo "==> Signing ${BUNDLE_DIR} with identity: ${IDENTITY}"
CODESIGN_OPTIONS=(--force --deep --sign "$IDENTITY")
if [[ "${PIGEON_HARDENED_RUNTIME:-}" == 1 ]] || is_developer_id "$IDENTITY"; then
    CODESIGN_OPTIONS+=(--options runtime --timestamp)
fi
codesign "${CODESIGN_OPTIONS[@]}" "$BUNDLE_DIR"

# Finder and the Dock reload the icon when the bundle's date changes.
touch "$BUNDLE_DIR"

echo "==> Verifying code signature..."
codesign --verify --deep --strict --verbose=2 "$BUNDLE_DIR"
codesign -dvvv "$BUNDLE_DIR" 2>&1

if [[ "${PIGEON_SKIP_VERIFY_EXEC:-0}" == 1 ]]; then
    echo "==> Skipping signed bundle execution check (PIGEON_SKIP_VERIFY_EXEC=1)."
else
    echo "==> Smoke-testing signed bundle launch under AMFI..."
    VERIFY_OUT="$("$MACOS_DIR/$BIN_NAME" --verify-bundle)"
    echo "$VERIFY_OUT"

    expect_output() {
        grep -qxF "$1" <<< "$VERIFY_OUT" || fail "Signed bundle did not report '$1'"
    }
    expect_output "Pigeon ${VERSION}"
    expect_output "bundle_id = Some(\"${BUNDLE_ID}\")"
    expect_output "data_identity = \"${BUNDLE_ID}\""
fi

echo "==> Successfully built, signed, and verified ${BUNDLE_DIR}"

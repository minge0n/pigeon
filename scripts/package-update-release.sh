#!/usr/bin/env bash
#
# Builds a signed release with separate installer and auto-updater artifacts:
#   target/release/update/Pigeon-<version>-<target>.dmg
#   target/release/update/Pigeon-<version>-<target>.zip
#   target/release/update/latest.json
#
# The Ed25519 private key comes from the first of these that is set:
#   PIGEON_UPDATER_SIGNING_KEY_FILE  File from `pigeon-release-signer keygen --out <file>`.
#   PIGEON_UPDATER_SIGNING_KEY       The private key itself, for CI.
#   ~/.config/pigeon/updater-signing.key
# The script stops when the private key does not belong to the public key inside the app.
# Optional:
#   PIGEON_RELEASE_CHANNEL           stable (default) or alpha.
#   PIGEON_UPDATER_PUBKEY            Another public key to put in the app.
#                                    Default: DEFAULT_UPDATER_PUBLIC_KEY in
#                                    crates/pigeon-updater/src/updater.rs
#   PIGEON_RELEASE_DOWNLOAD_URL      Folder address for the archive. Default: the GitHub release
#                                    for v<version>, or for alpha-<version> on the alpha channel.
#   PIGEON_RELEASE_NOTES_FILE        Text that Pigeon shows under "What's new".
#   PIGEON_APP_BUNDLE                Path to a prebuilt Pigeon.app (skips package-macos-app.sh).
#   PIGEON_RELEASE_SIGNER            Path to a prebuilt pigeon-release-signer binary.
#   PIGEON_UPDATE_DIR                Output directory (default: target/release/update).
#   PIGEON_EXTRA_ARTIFACTS           Optional newline-separated list of `<target>=<archive-path>`
#                                    entries (e.g. linux-x86_64 and windows-x86_64) to copy into
#                                    PIGEON_UPDATE_DIR and sign into the same latest.json.
#   APPLE_NOTARY_KEY_P8 / APPLE_NOTARY_KEY_PATH, APPLE_NOTARY_KEY_ID, APPLE_NOTARY_ISSUER_ID
#                                    Primary App Store Connect API Key notarization.
#   APPLE_ID, APPLE_TEAM_ID, APPLE_APP_SPECIFIC_PASSWORD
#                                    Fallback Apple ID notarization.
# scripts/package-macos-app.sh lists the variables for signing and for the bundle identifier.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

fail() {
    echo "ERROR: $*" >&2
    exit 1
}

DEFAULT_KEY_FILE="$HOME/.config/pigeon/updater-signing.key"
KEY_OPTIONS=()
if [[ -n "${PIGEON_UPDATER_SIGNING_KEY_FILE:-}" ]]; then
    KEY_OPTIONS=(--key "$PIGEON_UPDATER_SIGNING_KEY_FILE")
elif [[ -z "${PIGEON_UPDATER_SIGNING_KEY:-}" ]]; then
    [[ -f "$DEFAULT_KEY_FILE" ]] ||
        fail "Set PIGEON_UPDATER_SIGNING_KEY_FILE or PIGEON_UPDATER_SIGNING_KEY."
    KEY_OPTIONS=(--key "$DEFAULT_KEY_FILE")
fi

case "$(uname -m)" in
    arm64) TARGET="macos-aarch64" ;;
    x86_64) TARGET="macos-x86_64" ;;
    *) fail "Unsupported processor: $(uname -m)" ;;
esac

if [[ -n "${PIGEON_RELEASE_SIGNER:-}" ]]; then
    SIGNER="$PIGEON_RELEASE_SIGNER"
else
    echo "==> Building the release signer..."
    cargo build --release --locked -p pigeon-updater --bin pigeon-release-signer
    SIGNER="$ROOT_DIR/target/release/pigeon-release-signer"
fi
require_private_key_for() {
    "$SIGNER" public-key --expect "$1" ${KEY_OPTIONS[@]+"${KEY_OPTIONS[@]}"} > /dev/null ||
        fail "Installed copies would refuse this release: it needs the private key of $1."
}

DEFAULT_UPDATER_PUBLIC_KEY="$(sed -nE 's/^pub const DEFAULT_UPDATER_PUBLIC_KEY: &str = "([^"]+)";$/\1/p' crates/pigeon-updater/src/updater.rs)"
echo "==> Checking the update signing key..."
require_private_key_for "${PIGEON_UPDATER_PUBKEY:-$DEFAULT_UPDATER_PUBLIC_KEY}"

NOTARIZE=0
NOTARY_MODE=""
if NOTARY_MODE="$("$ROOT_DIR/scripts/notarize-macos.sh" --check 2>/dev/null)"; then
    NOTARIZE=1
    export PIGEON_HARDENED_RUNTIME=1
fi

if [[ -n "${PIGEON_APP_BUNDLE:-}" ]]; then
    APP="$PIGEON_APP_BUNDLE"
    [[ -d "$APP" ]] || fail "PIGEON_APP_BUNDLE not found: $APP"
else
    "$ROOT_DIR/scripts/package-macos-app.sh"
    APP="$ROOT_DIR/target/release/bundle/Pigeon.app"
fi

APP_PUBLIC_KEY="$(plutil -extract PigeonUpdaterPublicKey raw -o - "$APP/Contents/Info.plist")"
require_private_key_for "$APP_PUBLIC_KEY"
VERSION="$(plutil -extract CFBundleShortVersionString raw -o - "$APP/Contents/Info.plist")"
MAX_SCHEMA_VERSION="$(plutil -extract PigeonMaxSchemaVersion raw -o - "$APP/Contents/Info.plist")"
MIN_MACOS="$(plutil -extract LSMinimumSystemVersion raw -o - "$APP/Contents/Info.plist")"
UPDATE_DIR="${PIGEON_UPDATE_DIR:-$ROOT_DIR/target/release/update}"
ARCHIVE="$UPDATE_DIR/Pigeon-${VERSION}-${TARGET}.zip"
DMG="$UPDATE_DIR/Pigeon-${VERSION}-${TARGET}.dmg"
MANIFEST="$UPDATE_DIR/latest.json"
RELEASE_TAG="v${VERSION}"
if [[ "${PIGEON_RELEASE_CHANNEL:-stable}" == alpha ]]; then
    RELEASE_TAG="alpha-${VERSION}"
fi
DOWNLOAD_URL="${PIGEON_RELEASE_DOWNLOAD_URL:-https://github.com/minge0n/pigeon/releases/download/${RELEASE_TAG}}"

mkdir -p "$UPDATE_DIR"
rm -f "$ARCHIVE" "$DMG"
archive_app() {
    ditto -c -k --sequesterRsrc --keepParent "$APP" "$1"
}

if [[ "$NOTARIZE" == 1 ]]; then
    echo "==> Notarizing Pigeon.app (${NOTARY_MODE})..."
    NOTARY_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pigeon-notary.XXXXXX")"
    NOTARY_ARCHIVE="$NOTARY_DIR/Pigeon.zip"
    archive_app "$NOTARY_ARCHIVE"
    "$ROOT_DIR/scripts/notarize-macos.sh" submit "$NOTARY_ARCHIVE"
    xcrun stapler staple "$APP"
    rm -rf "$NOTARY_DIR"
else
    echo "==> Skipping notarization: no App Store Connect API Key or Apple ID notarization credentials set."
fi

echo "==> Creating ${ARCHIVE}..."
archive_app "$ARCHIVE"

echo "==> Signing the update..."
NOTES_OPTIONS=()
if [[ -n "${PIGEON_RELEASE_NOTES_FILE:-}" ]]; then
    NOTES_OPTIONS=(--notes-file "$PIGEON_RELEASE_NOTES_FILE")
fi
"$SIGNER" sign \
    --archive "$ARCHIVE" \
    --version "$VERSION" \
    --target "$TARGET" \
    --url "${DOWNLOAD_URL%/}/$(basename "$ARCHIVE")" \
    --min-macos-version "$MIN_MACOS" \
    --max-schema-version "$MAX_SCHEMA_VERSION" \
    --public-key "$APP_PUBLIC_KEY" \
    --manifest "$MANIFEST" \
    ${KEY_OPTIONS[@]+"${KEY_OPTIONS[@]}"} \
    ${NOTES_OPTIONS[@]+"${NOTES_OPTIONS[@]}"}

EXTRA_SIGNED_FILES=()
if [[ -n "${PIGEON_EXTRA_ARTIFACTS:-}" ]]; then
    while IFS= read -r entry; do
        [[ -n "$entry" ]] || continue
        [[ "$entry" == *=* ]] || fail "Invalid PIGEON_EXTRA_ARTIFACTS entry (expected target=path): $entry"
        EXTRA_TARGET="${entry%%=*}"
        EXTRA_SRC="${entry#*=}"
        [[ -n "$EXTRA_TARGET" && -n "$EXTRA_SRC" ]] ||
            fail "Invalid PIGEON_EXTRA_ARTIFACTS entry (expected target=path): $entry"
        [[ -f "$EXTRA_SRC" ]] || fail "Extra artifact not found for ${EXTRA_TARGET}: ${EXTRA_SRC}"
        EXTRA_BASENAME="$(basename "$EXTRA_SRC")"
        [[ "$EXTRA_BASENAME" == "Pigeon-${VERSION}-${EXTRA_TARGET}."* ]] ||
            fail "Extra artifact '${EXTRA_BASENAME}' does not match expected prefix 'Pigeon-${VERSION}-${EXTRA_TARGET}.'"
        EXTRA_DEST="$UPDATE_DIR/$EXTRA_BASENAME"
        if [[ ! "$EXTRA_SRC" -ef "$EXTRA_DEST" ]]; then
            cp "$EXTRA_SRC" "$EXTRA_DEST"
        fi
        echo "==> Signing ${EXTRA_TARGET} archive (${EXTRA_BASENAME})..."
        "$SIGNER" sign \
            --archive "$EXTRA_DEST" \
            --version "$VERSION" \
            --target "$EXTRA_TARGET" \
            --url "${DOWNLOAD_URL%/}/${EXTRA_BASENAME}" \
            --max-schema-version "$MAX_SCHEMA_VERSION" \
            --public-key "$APP_PUBLIC_KEY" \
            --manifest "$MANIFEST" \
            ${KEY_OPTIONS[@]+"${KEY_OPTIONS[@]}"}
        EXTRA_SIGNED_FILES+=("$EXTRA_DEST")
    done <<< "$PIGEON_EXTRA_ARTIFACTS"
fi

echo "==> Creating ${DMG}..."
"$ROOT_DIR/scripts/package-macos-dmg.sh" "$APP" "$DMG" "Pigeon"

APP_SIGNATURE="$(codesign -dv --verbose=4 "$APP" 2>&1 || true)"
if grep -q '^Authority=Developer ID Application:' <<< "$APP_SIGNATURE"; then
    DMG_IDENTITY="${PIGEON_CODESIGN_IDENTITY:-${CODESIGN_IDENTITY:-}}"
    if [[ -z "$DMG_IDENTITY" || "$DMG_IDENTITY" == "-" ]]; then
        DMG_IDENTITY="$(sed -nE 's/^Authority=(Developer ID Application: .*)$/\1/p' <<< "$APP_SIGNATURE" | head -n 1)"
    fi
    echo "==> Signing ${DMG} with identity: ${DMG_IDENTITY}"
    codesign --force --timestamp --sign "$DMG_IDENTITY" "$DMG"
    codesign --verify --strict --verbose=2 "$DMG"
    if [[ "$NOTARIZE" == 1 ]]; then
        echo "==> Notarizing ${DMG} (${NOTARY_MODE})..."
        "$ROOT_DIR/scripts/notarize-macos.sh" submit "$DMG"
        xcrun stapler staple "$DMG"
        xcrun stapler validate "$DMG"
    fi
fi

if [[ "${PIGEON_RELEASE_CHANNEL:-stable}" == alpha ]]; then
    echo "==> Upload installer and archive to ${DOWNLOAD_URL}, then latest.json to the rolling alpha prerelease:"
else
    echo "==> Upload all files to ${DOWNLOAD_URL}, latest.json last:"
fi
echo "    $DMG"
echo "    $ARCHIVE"
for extra_file in ${EXTRA_SIGNED_FILES[@]+"${EXTRA_SIGNED_FILES[@]}"}; do
    echo "    $extra_file"
done
echo "    $MANIFEST"

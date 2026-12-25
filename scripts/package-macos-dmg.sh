#!/usr/bin/env bash
#
# Builds a commercial studio-white Retina macOS DMG installer 100% headlessly
# without Finder AppleScript or focus theft.
#
# Usage:
#   scripts/package-macos-dmg.sh <app-bundle> <output-dmg> [volume-name]
#
# Optional environment variables (used when positional args are omitted):
#   PIGEON_APP_BUNDLE   Path to signed Pigeon.app bundle
#   PIGEON_DMG_OUTPUT   Destination .dmg path
#   PIGEON_DMG_VOLNAME  Mounted volume name (default: Pigeon)
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

fail() {
    echo "ERROR: $*" >&2
    exit 1
}

usage() {
    cat <<'EOF' >&2
Usage:
  scripts/package-macos-dmg.sh <app-bundle> <output-dmg> [volume-name]
EOF
    exit 2
}

if [[ $# -eq 1 && ( "$1" == "-h" || "$1" == "--help" ) ]]; then
    usage
fi
if [[ $# -gt 3 ]]; then
    usage
fi

APP_BUNDLE="${1:-${PIGEON_APP_BUNDLE:-}}"
APP_BUNDLE="${APP_BUNDLE%/}"
OUTPUT_DMG="${2:-${PIGEON_DMG_OUTPUT:-}}"
VOLNAME="${3:-${PIGEON_DMG_VOLNAME:-Pigeon}}"

[[ -n "$APP_BUNDLE" && -n "$OUTPUT_DMG" ]] || usage
[[ -d "$APP_BUNDLE" ]] || fail "App bundle not found: $APP_BUNDLE"
[[ -n "$VOLNAME" ]] || fail "Volume name must not be empty"

APP_NAME="$(basename "$APP_BUNDLE")"
STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pigeon-dmg.XXXXXX")"
BG_DIR="$STAGE_DIR/bg"
MOUNT_DIR="$STAGE_DIR/mount"
TEMP_DMG="$STAGE_DIR/temp.dmg"
MOUNTED=0

cleanup() {
    if [[ "$MOUNTED" == 1 ]]; then
        /usr/bin/hdiutil detach "$MOUNT_DIR" -quiet 2>/dev/null ||
            /usr/bin/hdiutil detach "$MOUNT_DIR" -force -quiet 2>/dev/null || true
    fi
    rm -rf "$STAGE_DIR"
}
trap cleanup EXIT

/usr/bin/swift "$ROOT_DIR/scripts/generate-dmg-layout.swift" render-bg "$BG_DIR"
/usr/bin/tiffutil -cathidpicheck \
    "$BG_DIR/background.png" \
    "$BG_DIR/background@2x.png" \
    -out "$BG_DIR/background.tiff" > /dev/null

APP_MB="$(du -sm "$APP_BUNDLE" | awk '{print $1}')"
DMG_MB=$((APP_MB + 32))
if (( DMG_MB < 64 )); then
    DMG_MB=64
fi

/usr/bin/hdiutil create \
    -size "${DMG_MB}m" \
    -fs HFS+ \
    -volname "$VOLNAME" \
    -type UDIF \
    -ov "$TEMP_DMG" > /dev/null

mkdir -p "$MOUNT_DIR"
/usr/bin/hdiutil attach \
    -readwrite \
    -noverify \
    -noautoopen \
    -nobrowse \
    -mountpoint "$MOUNT_DIR" \
    "$TEMP_DMG" > /dev/null
MOUNTED=1

touch "$MOUNT_DIR/.metadata_never_index"
/usr/bin/chflags hidden "$MOUNT_DIR/.metadata_never_index"

/usr/bin/ditto "$APP_BUNDLE" "$MOUNT_DIR/$APP_NAME"
ln -s /Applications "$MOUNT_DIR/Applications"

mkdir -p "$MOUNT_DIR/.background"
cp "$BG_DIR/background.tiff" "$MOUNT_DIR/.background/background.tiff"
/usr/bin/chflags hidden "$MOUNT_DIR/.background"

for hidden_entry in .fseventsd .Trashes; do
    if [[ -e "$MOUNT_DIR/$hidden_entry" ]]; then
        /usr/bin/chflags hidden "$MOUNT_DIR/$hidden_entry"
    fi
done

/usr/bin/swift "$ROOT_DIR/scripts/generate-dmg-layout.swift" \
    write-dsstore "$MOUNT_DIR" "$APP_NAME" "$VOLNAME"

sync

detached=0
for _ in 1 2 3 4 5; do
    if /usr/bin/hdiutil detach "$MOUNT_DIR" -quiet 2>/dev/null; then
        MOUNTED=0
        detached=1
        break
    fi
    sleep 1
done
if [[ "$detached" != 1 ]]; then
    fail "Failed to detach temporary DMG mount at $MOUNT_DIR"
fi

mkdir -p "$(dirname "$OUTPUT_DMG")"
rm -f "$OUTPUT_DMG"
/usr/bin/hdiutil convert "$TEMP_DMG" \
    -format UDZO \
    -imagekey zlib-level=9 \
    -ov \
    -o "$OUTPUT_DMG" > /dev/null

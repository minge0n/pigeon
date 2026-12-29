#!/usr/bin/env bash
#
# Builds and packages target/release/update/Pigeon-<version>-<target>.tar.gz for Linux.
# Every variable is optional:
#   PIGEON_RELEASE_CHANNEL    stable (default) or alpha.
#   PIGEON_TARGET             linux-x86_64 or linux-aarch64 (default: detected from uname -m).
#   PIGEON_BUNDLE_ID          Application data identity (default: DEFAULT_BUNDLE_ID).
#   PIGEON_PREBUILT_BIN       Path to a prebuilt Linux pigeon ELF binary (skips cargo build).
#   PIGEON_UPDATE_DIR         Output directory (default: target/release/update).
#   PIGEON_SKIP_VERIFY_EXEC   Set to 1 to skip running --verify-bundle on Linux hosts.
#   PIGEON_GOOGLE_CLIENT_ID / SECRET, PIGEON_GOOGLE_CALENDAR_CLIENT_ID / SECRET,
#   PIGEON_MICROSOFT_CLIENT_ID / SECRET   Optional compile-time OAuth config.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

fail() {
    echo "ERROR: $*" >&2
    exit 1
}

rust_constant() {
    sed -nE "s/^pub const $1: &str = \"([^\"]+)\";\$/\\1/p" "$2"
}

find_python() {
    if command -v python3 >/dev/null 2>&1; then
        echo "python3"
    elif command -v python >/dev/null 2>&1; then
        echo "python"
    else
        fail "Need python3 or python to verify release metadata."
    fi
}

DEFAULT_BUNDLE_ID="$(rust_constant DEFAULT_BUNDLE_ID crates/pigeon-core/src/app_identity.rs)"
BUNDLE_ID="${PIGEON_BUNDLE_ID:-$DEFAULT_BUNDLE_ID}"
[[ "$BUNDLE_ID" =~ ^[A-Za-z0-9.-]+$ ]] || fail "Invalid bundle identifier: '$BUNDLE_ID'"

MAX_SCHEMA_VERSION="$(sed -nE 's/^pub const SCHEMA_VERSION: i32 = ([0-9]+);$/\1/p' crates/pigeon-store/src/schema.rs)"
[[ -n "$MAX_SCHEMA_VERSION" ]] || fail "No SCHEMA_VERSION in crates/pigeon-store/src/schema.rs"

if [[ -n "${PIGEON_TARGET:-}" ]]; then
    TARGET="$PIGEON_TARGET"
else
    case "$(uname -m)" in
        x86_64|amd64) TARGET="linux-x86_64" ;;
        aarch64|arm64) TARGET="linux-aarch64" ;;
        *) fail "Unsupported Linux processor: $(uname -m)" ;;
    esac
fi

case "$TARGET" in
    linux-x86_64|linux-aarch64) ;;
    *) fail "Unsupported Linux release target: $TARGET" ;;
esac

VERSION="$("$ROOT_DIR/scripts/release-version.sh" "${PIGEON_RELEASE_CHANNEL:-stable}")"
UPDATE_DIR="${PIGEON_UPDATE_DIR:-$ROOT_DIR/target/release/update}"
PACKAGE_NAME="Pigeon-${VERSION}-${TARGET}"
ARCHIVE="$UPDATE_DIR/${PACKAGE_NAME}.tar.gz"
DESKTOP_SRC="$ROOT_DIR/bundle/Pigeon.desktop"
ICON_SRC="$ROOT_DIR/bundle/pigeon.svg"

[[ -f "$DESKTOP_SRC" ]] || fail "Missing desktop entry: $DESKTOP_SRC"
[[ -f "$ICON_SRC" ]] || fail "Missing icon: $ICON_SRC"

if [[ -n "${PIGEON_PREBUILT_BIN:-}" ]]; then
    [[ -f "$PIGEON_PREBUILT_BIN" ]] || fail "PIGEON_PREBUILT_BIN not found: $PIGEON_PREBUILT_BIN"
    RELEASE_BIN="$PIGEON_PREBUILT_BIN"
    echo "==> Using prebuilt Linux binary (${RELEASE_BIN})..."
else
    echo "==> Building Linux release binary (pigeon ${VERSION}, ${TARGET})..."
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
    for var in \
        PIGEON_GOOGLE_CLIENT_ID \
        PIGEON_GOOGLE_CLIENT_SECRET \
        PIGEON_GOOGLE_CALENDAR_CLIENT_ID \
        PIGEON_GOOGLE_CALENDAR_CLIENT_SECRET \
        PIGEON_MICROSOFT_CLIENT_ID \
        PIGEON_MICROSOFT_CLIENT_SECRET; do
        if [[ -n "${!var:-}" ]]; then
            BUILD_ENV+=("${var}=${!var}")
        fi
    done
    env "${BUILD_ENV[@]}" cargo build --release --locked --bin pigeon
    RELEASE_BIN="$ROOT_DIR/target/release/pigeon"
fi

[[ -f "$RELEASE_BIN" ]] || fail "Expected release binary not found at $RELEASE_BIN"

PYTHON_BIN="$(find_python)"
echo "==> Verifying ELF header and embedded release metadata..."
"$PYTHON_BIN" - "$RELEASE_BIN" "$VERSION" "$MAX_SCHEMA_VERSION" <<'PY'
import sys

binary_path, version, schema = sys.argv[1], sys.argv[2], sys.argv[3]
with open(binary_path, "rb") as handle:
    data = handle.read()

if not data.startswith(b"\x7fELF"):
    sys.stderr.write(f"ERROR: {binary_path} is not an ELF executable.\n")
    sys.exit(1)

expected = f"PIGEON_RELEASE_META_V1\0version={version}\0max_schema_version={schema}\0".encode("utf-8")
if expected not in data:
    sys.stderr.write(
        f"ERROR: {binary_path} is missing embedded release metadata for version={version}, max_schema_version={schema}.\n"
    )
    sys.exit(1)
PY

if [[ "$(uname -s)" == Linux && "${PIGEON_SKIP_VERIFY_EXEC:-0}" != 1 ]]; then
    echo "==> Smoke-testing Linux binary (--verify-bundle)..."
    chmod +x "$RELEASE_BIN"
    VERIFY_OUT="$("$RELEASE_BIN" --verify-bundle)"
    echo "$VERIFY_OUT"
    for expected_line in \
        "Pigeon ${VERSION}" \
        "data_identity = \"${BUNDLE_ID}\"" \
        "max_schema_version = ${MAX_SCHEMA_VERSION}"; do
        grep -qxF "$expected_line" <<< "$VERIFY_OUT" ||
            fail "Linux binary did not report '${expected_line}'"
    done
fi

STAGE_DIR=""
cleanup() {
    if [[ -n "$STAGE_DIR" ]]; then
        rm -rf "$STAGE_DIR"
    fi
}
trap cleanup EXIT

STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pigeon-linux-pkg.XXXXXX")"
PKG_DIR="$STAGE_DIR/$PACKAGE_NAME"
mkdir -p "$PKG_DIR" "$UPDATE_DIR"

cp "$RELEASE_BIN" "$PKG_DIR/pigeon"
chmod 0755 "$PKG_DIR/pigeon"
cp "$DESKTOP_SRC" "$PKG_DIR/Pigeon.desktop"
cp "$ICON_SRC" "$PKG_DIR/pigeon.svg"
cp "$ROOT_DIR/LICENSE" "$ROOT_DIR/THIRD_PARTY_NOTICES.md" "$PKG_DIR/"
chmod 0644 "$PKG_DIR/Pigeon.desktop" "$PKG_DIR/pigeon.svg" "$PKG_DIR/LICENSE" "$PKG_DIR/THIRD_PARTY_NOTICES.md"

rm -f "$ARCHIVE"
echo "==> Creating ${ARCHIVE}..."
COPYFILE_DISABLE=1 tar -C "$STAGE_DIR" -czf "$ARCHIVE" "$PACKAGE_NAME"

ARCHIVE_LISTING="$(tar -tzf "$ARCHIVE")"
for expected_entry in \
    "${PACKAGE_NAME}/pigeon" \
    "${PACKAGE_NAME}/Pigeon.desktop" \
    "${PACKAGE_NAME}/pigeon.svg" \
    "${PACKAGE_NAME}/LICENSE" \
    "${PACKAGE_NAME}/THIRD_PARTY_NOTICES.md"; do
    grep -qxF "$expected_entry" <<< "$ARCHIVE_LISTING" ||
        fail "Archive ${ARCHIVE} is missing ${expected_entry}"
done

echo "==> Packaged Linux release archive: ${ARCHIVE}"

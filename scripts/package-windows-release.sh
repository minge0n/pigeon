#!/usr/bin/env bash
#
# Builds and packages target/release/update/Pigeon-<version>-<target>.zip for Windows.
# Every variable is optional:
#   PIGEON_RELEASE_CHANNEL    stable (default) or alpha.
#   PIGEON_TARGET             windows-x86_64 or windows-aarch64 (default: detected from arch).
#   PIGEON_BUNDLE_ID          Application data identity (default: DEFAULT_BUNDLE_ID).
#   PIGEON_PREBUILT_BIN       Path to a prebuilt Windows pigeon.exe PE binary (skips cargo build).
#   PIGEON_UPDATE_DIR         Output directory (default: target/release/update).
#   PIGEON_SKIP_VERIFY_EXEC   Set to 1 to skip running --verify-bundle on Windows hosts.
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
        fail "Need python3 or python to verify metadata and create zip archives."
    fi
}

remap_prefix_flags() {
    local dir="$1"
    local alias="$2"
    local flags="--remap-path-prefix=${dir}=${alias}"
    if command -v cygpath >/dev/null 2>&1; then
        local win_bs win_fs
        win_bs="$(cygpath -w "$dir")"
        win_fs="$(cygpath -m "$dir")"
        flags="${flags} --remap-path-prefix=${win_bs}=${alias} --remap-path-prefix=${win_fs}=${alias}"
    fi
    printf '%s' "$flags"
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
        x86_64|amd64) TARGET="windows-x86_64" ;;
        aarch64|arm64) TARGET="windows-aarch64" ;;
        *) fail "Unsupported Windows processor: $(uname -m)" ;;
    esac
fi

case "$TARGET" in
    windows-x86_64|windows-aarch64) ;;
    *) fail "Unsupported Windows release target: $TARGET" ;;
esac

VERSION="$("$ROOT_DIR/scripts/release-version.sh" "${PIGEON_RELEASE_CHANNEL:-stable}")"
UPDATE_DIR="${PIGEON_UPDATE_DIR:-$ROOT_DIR/target/release/update}"
PACKAGE_NAME="Pigeon-${VERSION}-${TARGET}"
ARCHIVE="$UPDATE_DIR/${PACKAGE_NAME}.zip"

if [[ -n "${PIGEON_PREBUILT_BIN:-}" ]]; then
    [[ -f "$PIGEON_PREBUILT_BIN" ]] || fail "PIGEON_PREBUILT_BIN not found: $PIGEON_PREBUILT_BIN"
    RELEASE_BIN="$PIGEON_PREBUILT_BIN"
    echo "==> Using prebuilt Windows binary (${RELEASE_BIN})..."
else
    echo "==> Building Windows release binary (pigeon.exe ${VERSION}, ${TARGET})..."
    CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
    REMAP_RUSTFLAGS="$(remap_prefix_flags "$HOME" /build/home)"
    if [[ -n "${USERPROFILE:-}" ]]; then
        REMAP_RUSTFLAGS="${REMAP_RUSTFLAGS} $(remap_prefix_flags "$USERPROFILE" /build/home)"
    fi
    REMAP_RUSTFLAGS="${REMAP_RUSTFLAGS} $(remap_prefix_flags "$CARGO_HOME_DIR" /build/cargo)"
    REMAP_RUSTFLAGS="${REMAP_RUSTFLAGS} $(remap_prefix_flags "$ROOT_DIR" /build/pigeon)"
    COMBINED_RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }${REMAP_RUSTFLAGS}"
    BUILD_ENV=(
        "PIGEON_BUNDLE_ID=$BUNDLE_ID"
        "PIGEON_BUILD_VERSION=$VERSION"
        "RUSTFLAGS=$COMBINED_RUSTFLAGS"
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
    RELEASE_BIN="$ROOT_DIR/target/release/pigeon.exe"
fi

[[ -f "$RELEASE_BIN" ]] || fail "Expected release binary not found at $RELEASE_BIN"

PYTHON_BIN="$(find_python)"
echo "==> Verifying PE header and embedded release metadata..."
"$PYTHON_BIN" - "$RELEASE_BIN" "$VERSION" "$MAX_SCHEMA_VERSION" <<'PY'
import sys

binary_path, version, schema = sys.argv[1], sys.argv[2], sys.argv[3]
with open(binary_path, "rb") as handle:
    data = handle.read()

if not data.startswith(b"MZ"):
    sys.stderr.write(f"ERROR: {binary_path} is not a Windows PE executable.\n")
    sys.exit(1)

expected = f"PIGEON_RELEASE_META_V1\0version={version}\0max_schema_version={schema}\0".encode("utf-8")
if expected not in data:
    sys.stderr.write(
        f"ERROR: {binary_path} is missing embedded release metadata for version={version}, max_schema_version={schema}.\n"
    )
    sys.exit(1)
PY

if [[ "$(uname -s)" == MINGW* || "$(uname -s)" == MSYS* || "$(uname -s)" == CYGWIN* ]] &&
    [[ "${PIGEON_SKIP_VERIFY_EXEC:-0}" != 1 ]]; then
    echo "==> Smoke-testing Windows binary (--verify-bundle)..."
    VERIFY_OUT="$("$RELEASE_BIN" --verify-bundle | tr -d '\r')"
    echo "$VERIFY_OUT"
    for expected_line in \
        "Pigeon ${VERSION}" \
        "data_identity = \"${BUNDLE_ID}\"" \
        "max_schema_version = ${MAX_SCHEMA_VERSION}"; do
        grep -qxF "$expected_line" <<< "$VERIFY_OUT" ||
            fail "Windows binary did not report '${expected_line}'"
    done
fi

STAGE_DIR=""
cleanup() {
    if [[ -n "$STAGE_DIR" ]]; then
        rm -rf "$STAGE_DIR"
    fi
}
trap cleanup EXIT

STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pigeon-windows-pkg.XXXXXX")"
PKG_DIR="$STAGE_DIR/$PACKAGE_NAME"
mkdir -p "$PKG_DIR" "$UPDATE_DIR"

cp "$RELEASE_BIN" "$PKG_DIR/pigeon.exe"
cp "$ROOT_DIR/LICENSE" "$ROOT_DIR/THIRD_PARTY_NOTICES.md" "$PKG_DIR/"

rm -f "$ARCHIVE"
echo "==> Creating ${ARCHIVE}..."
"$PYTHON_BIN" - "$STAGE_DIR" "$PACKAGE_NAME" "$ARCHIVE" <<'PY'
import os
import sys
import zipfile

stage_dir, package_name, archive_path = sys.argv[1], sys.argv[2], sys.argv[3]
pkg_dir = os.path.join(stage_dir, package_name)
entries = sorted(os.listdir(pkg_dir))

with zipfile.ZipFile(archive_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
    for name in entries:
        src = os.path.join(pkg_dir, name)
        arcname = f"{package_name}/{name}"
        info = zipfile.ZipInfo(arcname, date_time=(2026, 1, 1, 0, 0, 0))
        info.compress_type = zipfile.ZIP_DEFLATED
        info.external_attr = (0o755 if name.endswith(".exe") else 0o644) << 16
        with open(src, "rb") as handle:
            zf.writestr(info, handle.read())

with open(archive_path, "rb") as handle:
    magic = handle.read(4)
if magic != b"PK\x03\x04":
    sys.stderr.write(f"ERROR: {archive_path} does not have a valid PKZIP header.\n")
    sys.exit(1)

with zipfile.ZipFile(archive_path, "r") as zf:
    names = set(zf.namelist())
for required in (
    f"{package_name}/pigeon.exe",
    f"{package_name}/LICENSE",
    f"{package_name}/THIRD_PARTY_NOTICES.md",
):
    if required not in names:
        sys.stderr.write(f"ERROR: {archive_path} is missing {required}.\n")
        sys.exit(1)
PY

echo "==> Packaged Windows release archive: ${ARCHIVE}"

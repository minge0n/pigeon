#!/usr/bin/env bash
#
# Publishes target/release/update, which package-update-release.sh built with
# PIGEON_RELEASE_CHANNEL=alpha, using a non-destructive dual-layer GitHub Releases layout:
#   1. Immutable per-version prerelease `alpha-<version>` holding all platform installers and
#      archives (`.dmg`, `.zip`, `.tar.gz`, `.AppImage`) forever.
#   2. Rolling `alpha` feed pointer prerelease hosting `latest.json` targeting `alpha-<version>`.
# Uploads nothing unless the version is strictly newer than the published alpha feed.
#
# Required:
#   GH_REPO                  owner/name of the repository
#   GH_TOKEN                 token that may write to its contents
#   PIGEON_RELEASE_COMMIT    full id of the commit that was built
# Optional:
#   PIGEON_RELEASE_NOTES_FILE    text of the release page
#   PIGEON_UPDATE_DIR            folder with the archive and latest.json
#   PIGEON_RELEASE_SIGNER        pigeon-release-signer program
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
UPDATE_DIR="${PIGEON_UPDATE_DIR:-$ROOT_DIR/target/release/update}"
SIGNER="${PIGEON_RELEASE_SIGNER:-$ROOT_DIR/target/release/pigeon-release-signer}"
MANIFEST="$UPDATE_DIR/latest.json"
FEED_TAG="alpha"

fail() {
    echo "ERROR: $*" >&2
    exit 1
}

extract_manifest_version() {
    local manifest="$1"
    if command -v jq >/dev/null 2>&1; then
        jq -er '.version | strings | select(length > 0)' "$manifest"
    elif command -v python3 >/dev/null 2>&1; then
        python3 -c '
import json, sys
with open(sys.argv[1], "r", encoding="utf-8") as handle:
    data = json.load(handle)
version = data.get("version")
if not isinstance(version, str) or not version:
    sys.exit(1)
print(version)
' "$manifest"
    elif command -v plutil >/dev/null 2>&1; then
        plutil -extract version raw -o - "$manifest"
    else
        fail "Need jq, python3, or plutil to read $manifest."
    fi
}

: "${GH_REPO:?}" "${PIGEON_RELEASE_COMMIT:?}"

VERSION="$(extract_manifest_version "$MANIFEST")"
[[ "$VERSION" == *-alpha.* ]] || fail "$VERSION is not an alpha version."
VERSION_TAG="alpha-${VERSION}"

verify_manifest_assets() {
    local manifest="$1"
    local prefix="https://github.com/$GH_REPO/releases/download/$VERSION_TAG/"
    local urls=""
    if command -v jq >/dev/null 2>&1; then
        urls="$(jq -r '.artifacts[]?.url // empty' "$manifest")"
    elif command -v python3 >/dev/null 2>&1; then
        urls="$(python3 -c '
import json, sys
with open(sys.argv[1], "r", encoding="utf-8") as handle:
    data = json.load(handle)
for artifact in (data.get("artifacts") or {}).values():
    url = artifact.get("url")
    if isinstance(url, str) and url:
        print(url)
' "$manifest")"
    else
        return 0
    fi
    local url asset_name
    while IFS= read -r url; do
        [[ -n "$url" ]] || continue
        if [[ "$url" == "${prefix}"* ]]; then
            asset_name="${url#"$prefix"}"
            [[ -f "$UPDATE_DIR/$asset_name" ]] ||
                fail "$manifest references $asset_name, which is missing from $UPDATE_DIR."
        fi
    done <<< "$urls"
}

if grep -qF "https://github.com/$GH_REPO/releases/download/$FEED_TAG/" "$MANIFEST"; then
    fail "$MANIFEST points to the rolling $FEED_TAG release instead of $VERSION_TAG."
fi

shopt -s nullglob
INSTALLERS=("$UPDATE_DIR/Pigeon-$VERSION-"*.dmg)
ARCHIVES=(
    "$UPDATE_DIR/Pigeon-$VERSION-"*.zip
    "$UPDATE_DIR/Pigeon-$VERSION-"*.tar.gz
    "$UPDATE_DIR/Pigeon-$VERSION-"*.AppImage
)
shopt -u nullglob
[[ "${#ARCHIVES[@]}" -gt 0 ]] || fail "$UPDATE_DIR has no archive of $VERSION."
[[ "${#INSTALLERS[@]}" -gt 0 ]] || fail "$UPDATE_DIR has no installer DMG of $VERSION."
verify_manifest_assets "$MANIFEST"

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pigeon-alpha.XXXXXX")"
trap 'rm -rf "$WORK_DIR"' EXIT

asset_names() {
    gh api --paginate "repos/$GH_REPO/releases/$1/assets" --jq '.[].name'
}

# Only a 404 means no rolling alpha feed exists yet. After any other error the published version
# is unknown, and continuing could replace a newer build.
FEED_EXISTS=false
if FEED_RELEASE_ID="$(gh api "repos/$GH_REPO/releases/tags/$FEED_TAG" --jq .id 2> "$WORK_DIR/error")"; then
    FEED_EXISTS=true
    PUBLISHED_ASSETS="$(asset_names "$FEED_RELEASE_ID")"
    if grep -qxF latest.json <<< "$PUBLISHED_ASSETS"; then
        gh release download "$FEED_TAG" --pattern latest.json --dir "$WORK_DIR"
        IS_NEWER="$("$SIGNER" is-newer --version "$VERSION" --published "$WORK_DIR/latest.json")"
        if [[ "$IS_NEWER" != true ]]; then
            echo "::notice::The alpha release already has $VERSION or a newer build. Nothing was published."
            exit 0
        fi
    fi
elif ! grep -qF "HTTP 404" "$WORK_DIR/error"; then
    cat "$WORK_DIR/error" >&2
    fail "Could not read the published alpha release."
fi

VERSION_NOTES="$WORK_DIR/version-notes.md"
: > "$VERSION_NOTES"
if [[ -n "${PIGEON_RELEASE_NOTES_FILE:-}" ]]; then
    [[ -f "${PIGEON_RELEASE_NOTES_FILE}" ]] ||
        fail "Release notes file not found: $PIGEON_RELEASE_NOTES_FILE"
    cat "$PIGEON_RELEASE_NOTES_FILE" > "$VERSION_NOTES"
fi
if ! grep -q '^<!-- pigeon-release-version: ' "$VERSION_NOTES"; then
    printf '\n<!-- pigeon-release-version: %s -->\n' "$VERSION" >> "$VERSION_NOTES"
fi
if ! grep -q '^<!-- pigeon-release-sha: ' "$VERSION_NOTES"; then
    printf '<!-- pigeon-release-sha: %s -->\n' "$PIGEON_RELEASE_COMMIT" >> "$VERSION_NOTES"
fi

# Publish the immutable per-version prerelease and its binaries before updating alpha/latest.json,
# so the feed never references an archive that is not live yet.
if gh api "repos/$GH_REPO/releases/tags/$VERSION_TAG" --jq .id > /dev/null 2> "$WORK_DIR/version-error"; then
    gh release upload "$VERSION_TAG" "${INSTALLERS[@]}" "${ARCHIVES[@]}" --clobber
    gh release edit "$VERSION_TAG" --prerelease --title "Pigeon $VERSION" --notes-file "$VERSION_NOTES"
elif grep -qF "HTTP 404" "$WORK_DIR/version-error"; then
    gh release create "$VERSION_TAG" --prerelease --target "$PIGEON_RELEASE_COMMIT" \
        --title "Pigeon $VERSION" --notes-file "$VERSION_NOTES" \
        "${INSTALLERS[@]}" "${ARCHIVES[@]}"
else
    cat "$WORK_DIR/version-error" >&2
    fail "Could not inspect per-version alpha release $VERSION_TAG."
fi

FEED_NOTES="$WORK_DIR/feed-notes.md"
{
    printf 'Rolling auto-updater feed for the Pigeon Alpha channel.\n\n'
    printf 'Latest alpha build: [**Pigeon %s**](https://github.com/%s/releases/tag/%s)\n\n' \
        "$VERSION" "$GH_REPO" "$VERSION_TAG"
    cat "$VERSION_NOTES"
} > "$FEED_NOTES"

FEED_TITLE="Pigeon Alpha Channel (Latest: $VERSION)"
if [[ "$FEED_EXISTS" != true ]]; then
    gh release create "$FEED_TAG" --prerelease --target "$PIGEON_RELEASE_COMMIT" \
        --title "$FEED_TITLE" --notes-file "$FEED_NOTES" "$MANIFEST"
else
    gh release upload "$FEED_TAG" "$MANIFEST" --clobber
    gh api --method PATCH "repos/$GH_REPO/git/refs/tags/$FEED_TAG" \
        -f sha="$PIGEON_RELEASE_COMMIT" -F force=true > /dev/null
    gh release edit "$FEED_TAG" --prerelease --title "$FEED_TITLE" --notes-file "$FEED_NOTES"
    while IFS= read -r asset; do
        case "$asset" in
            Pigeon-*.dmg|Pigeon-*.zip|Pigeon-*.tar.gz|Pigeon-*.AppImage)
                gh release delete-asset "$FEED_TAG" "$asset" --yes
                ;;
        esac
    done <<< "$PUBLISHED_ASSETS"
fi

echo "==> Published Pigeon $VERSION to $VERSION_TAG and updated the $FEED_TAG feed."

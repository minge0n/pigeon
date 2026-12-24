#!/usr/bin/env bash
#
# Publishes target/release/update, which package-update-release.sh built with
# PIGEON_RELEASE_CHANNEL=alpha, to the rolling GitHub prerelease with the tag alpha. Uploads nothing
# unless the version is higher than the published one.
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
TAG="alpha"

fail() {
    echo "ERROR: $*" >&2
    exit 1
}

: "${GH_REPO:?}" "${PIGEON_RELEASE_COMMIT:?}"

VERSION="$(plutil -extract version raw -o - "$MANIFEST")"
[[ "$VERSION" == *-alpha.* ]] || fail "$VERSION is not an alpha version."
ARCHIVES=("$UPDATE_DIR/Pigeon-$VERSION-"*.zip)
[[ -f "${ARCHIVES[0]}" ]] || fail "$UPDATE_DIR has no archive of $VERSION."
INSTALLERS=("$UPDATE_DIR/Pigeon-$VERSION-"*.dmg)
[[ -f "${INSTALLERS[0]}" ]] || fail "$UPDATE_DIR has no installer DMG of $VERSION."

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pigeon-alpha.XXXXXX")"
trap 'rm -rf "$WORK_DIR"' EXIT

asset_names() {
    gh api --paginate "repos/$GH_REPO/releases/$1/assets" --jq '.[].name'
}

# Only a 404 means that there is no release yet. After any other error the published version is
# unknown, and going on could replace a newer build.
RELEASE_ID=""
if RELEASE_ID="$(gh api "repos/$GH_REPO/releases/tags/$TAG" --jq .id 2> "$WORK_DIR/error")"; then
    PUBLISHED_ASSETS="$(asset_names "$RELEASE_ID")"
    if grep -qxF latest.json <<< "$PUBLISHED_ASSETS"; then
        gh release download "$TAG" --pattern latest.json --dir "$WORK_DIR"
        IS_NEWER="$("$SIGNER" is-newer --version "$VERSION" --published "$WORK_DIR/latest.json")"
        if [[ "$IS_NEWER" != true ]]; then
            echo "::notice::The alpha release already has $VERSION or a newer build. Nothing was published."
            exit 0
        fi
    fi
elif grep -qF "HTTP 404" "$WORK_DIR/error"; then
    gh release create "$TAG" --prerelease --target "$PIGEON_RELEASE_COMMIT" \
        --title "Pigeon $VERSION" --notes ""
    RELEASE_ID="$(gh api "repos/$GH_REPO/releases/tags/$TAG" --jq .id)"
else
    cat "$WORK_DIR/error" >&2
    fail "Could not read the published alpha release."
fi

# latest.json goes last, so the feed never names an archive that is not there yet.
gh release upload "$TAG" "${INSTALLERS[@]}" "${ARCHIVES[@]}" --clobber
gh release upload "$TAG" "$MANIFEST" --clobber

gh api --method PATCH "repos/$GH_REPO/git/refs/tags/$TAG" \
    -f sha="$PIGEON_RELEASE_COMMIT" -F force=true > /dev/null
NOTES_OPTIONS=(--notes "")
if [[ -n "${PIGEON_RELEASE_NOTES_FILE:-}" ]]; then
    NOTES_OPTIONS=(--notes-file "$PIGEON_RELEASE_NOTES_FILE")
fi
gh release edit "$TAG" --prerelease --title "Pigeon $VERSION" "${NOTES_OPTIONS[@]}"

PUBLISHED_ASSETS="$(asset_names "$RELEASE_ID")"
while IFS= read -r name; do
    if [[ ( "$name" == Pigeon-*.zip || "$name" == Pigeon-*.dmg ) && "$name" != "Pigeon-$VERSION-"* ]]; then
        gh release delete-asset "$TAG" "$name" --yes
    fi
done <<< "$PUBLISHED_ASSETS"

echo "==> Published Pigeon $VERSION to the $TAG prerelease."

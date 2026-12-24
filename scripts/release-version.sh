#!/usr/bin/env bash
#
# Prints the version of the build that the current commit gives on a release channel.
#
# Usage: ./scripts/release-version.sh stable|alpha
#   stable  The version in Cargo.toml, such as 1.0.0.
#   alpha   <major>.<minor>.<patch + 1>-alpha.<number of commits>, such as 1.0.1-alpha.150. It is
#           higher than the last Stable release and lower than the next one.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

fail() {
    echo "ERROR: $*" >&2
    exit 1
}

PACKAGE_ID="$(cargo pkgid -p gpui-mail)"
VERSION="${PACKAGE_ID##*[@#]}"

case "${1:-}" in
    stable)
        echo "$VERSION"
        ;;
    alpha)
        [[ "$VERSION" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]] ||
            fail "An alpha version needs <major>.<minor>.<patch> in Cargo.toml, not $VERSION."
        CORE="${BASH_REMATCH[1]}.${BASH_REMATCH[2]}.$((BASH_REMATCH[3] + 1))"
        IS_SHALLOW="$(git rev-parse --is-shallow-repository)"
        [[ "$IS_SHALLOW" == false ]] ||
            fail "This clone is shallow, so its commit count is wrong. Run: git fetch --unshallow"
        COMMIT_COUNT="$(git rev-list --count HEAD)"
        echo "${CORE}-alpha.${COMMIT_COUNT}"
        ;;
    *)
        fail "Usage: ./scripts/release-version.sh stable|alpha"
        ;;
esac

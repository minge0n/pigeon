#!/usr/bin/env bash
set -euo pipefail

fail() {
    echo "ERROR: $*" >&2
    exit 1
}

resolve_mode() {
    if [[ -n "${APPLE_NOTARY_KEY_ID:-}" && -n "${APPLE_NOTARY_ISSUER_ID:-}" ]]; then
        if [[ -n "${APPLE_NOTARY_KEY_PATH:-}" ]]; then
            [[ -f "$APPLE_NOTARY_KEY_PATH" ]] || fail "APPLE_NOTARY_KEY_PATH not found: $APPLE_NOTARY_KEY_PATH"
            echo "api-key-path"
            return 0
        fi
        if [[ -n "${APPLE_NOTARY_KEY_P8:-}" ]]; then
            echo "api-key-p8"
            return 0
        fi
    fi

    if [[ -n "${APPLE_ID:-}" && -n "${APPLE_TEAM_ID:-}" && -n "${APPLE_APP_SPECIFIC_PASSWORD:-}" ]]; then
        echo "apple-id"
        return 0
    fi

    return 1
}

usage() {
    cat <<'EOF' >&2
Usage:
  scripts/notarize-macos.sh --check
  scripts/notarize-macos.sh submit <artifact-path>
EOF
    exit 2
}

[[ $# -ge 1 ]] || usage

case "$1" in
    --check)
        [[ $# -eq 1 ]] || usage
        resolve_mode
        ;;
    submit)
        [[ $# -eq 2 ]] || usage
        ARTIFACT="$2"
        [[ -f "$ARTIFACT" ]] || fail "Artifact not found: $ARTIFACT"

        MODE="$(resolve_mode)" || fail "Notarization credentials are not configured. Set APPLE_NOTARY_KEY_P8 (or APPLE_NOTARY_KEY_PATH), APPLE_NOTARY_KEY_ID, and APPLE_NOTARY_ISSUER_ID, or APPLE_ID, APPLE_TEAM_ID, and APPLE_APP_SPECIFIC_PASSWORD."

        case "$MODE" in
            api-key-path)
                xcrun notarytool submit "$ARTIFACT" \
                    --key "$APPLE_NOTARY_KEY_PATH" \
                    --key-id "$APPLE_NOTARY_KEY_ID" \
                    --issuer "$APPLE_NOTARY_ISSUER_ID" \
                    --wait
                ;;
            api-key-p8)
                KEY_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pigeon-notary-key.XXXXXX")"
                trap 'rm -rf "$KEY_DIR"' EXIT
                KEY_FILE="$KEY_DIR/AuthKey_${APPLE_NOTARY_KEY_ID}.p8"
                (
                    umask 077
                    if [[ "$APPLE_NOTARY_KEY_P8" == *"-----BEGIN"* ]]; then
                        printf '%s\n' "$APPLE_NOTARY_KEY_P8" > "$KEY_FILE"
                    else
                        base64 --decode <<< "$APPLE_NOTARY_KEY_P8" > "$KEY_FILE"
                    fi
                )
                chmod 600 "$KEY_FILE"
                xcrun notarytool submit "$ARTIFACT" \
                    --key "$KEY_FILE" \
                    --key-id "$APPLE_NOTARY_KEY_ID" \
                    --issuer "$APPLE_NOTARY_ISSUER_ID" \
                    --wait
                ;;
            apple-id)
                xcrun notarytool submit "$ARTIFACT" \
                    --apple-id "$APPLE_ID" \
                    --team-id "$APPLE_TEAM_ID" \
                    --password "$APPLE_APP_SPECIFIC_PASSWORD" \
                    --wait
                ;;
        esac
        ;;
    *)
        usage
        ;;
esac

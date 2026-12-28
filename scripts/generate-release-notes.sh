#!/usr/bin/env bash
#
# Generates categorized Conventional Commits 1.0.0 release notes covering every commit between
# the previous published release and the target commit (zero skipped commits).
#
# Usage:
#   ./scripts/generate-release-notes.sh [options]
#
# Options:
#   --channel <alpha|stable>     Release channel (default: alpha)
#   --version <VERSION>          Release version (default: from scripts/release-version.sh)
#   --head <REV>                 Target commit ref (default: HEAD)
#   --base <REV>                 Explicit previous release commit or tag (skips auto-discovery)
#   --base-label <LABEL>         Display label for --base
#   --curr-ref <REF>             Compare target ref (default: alpha-<version> or v<version>)
#   --repo <OWNER/NAME>          GitHub repository slug (default: GH_REPO / origin / minge0n/pigeon)
#   --out <FILE>                 Write Markdown release notes to FILE instead of stdout
#   --plain-out <FILE>           Also write plain-text in-app updater notes to FILE
#   --offline                    Skip GitHub API lookups and use local git tags only
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(git rev-parse --show-toplevel 2>/dev/null || (cd "$SCRIPT_DIR/.." && pwd))"

CHANNEL="alpha"
VERSION=""
HEAD_REF="HEAD"
BASE_REV=""
BASE_LABEL=""
CURR_REF=""
REPO="${GH_REPO:-${GITHUB_REPOSITORY:-}}"
OUT_FILE=""
PLAIN_OUT_FILE=""
OFFLINE="${PIGEON_RELEASE_NOTES_OFFLINE:-0}"

fail() {
    echo "ERROR: $*" >&2
    exit 1
}

usage() {
    sed -n '3,19p' "$0" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --channel)
            CHANNEL="${2:-}"
            shift 2
            ;;
        --version)
            VERSION="${2:-}"
            shift 2
            ;;
        --head)
            HEAD_REF="${2:-}"
            shift 2
            ;;
        --base)
            BASE_REV="${2:-}"
            shift 2
            ;;
        --base-label)
            BASE_LABEL="${2:-}"
            shift 2
            ;;
        --curr-ref)
            CURR_REF="${2:-}"
            shift 2
            ;;
        --repo)
            REPO="${2:-}"
            shift 2
            ;;
        --out)
            OUT_FILE="${2:-}"
            shift 2
            ;;
        --plain-out)
            PLAIN_OUT_FILE="${2:-}"
            shift 2
            ;;
        --offline)
            OFFLINE=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            fail "Unknown argument: $1"
            ;;
    esac
done

case "$CHANNEL" in
    alpha|stable) ;;
    *) fail "Unsupported channel: $CHANNEL (expected alpha or stable)" ;;
esac

detect_repo() {
    local remote_url
    remote_url="$(git remote get-url origin 2>/dev/null || true)"
    remote_url="${remote_url%.git}"
    if [[ "$remote_url" =~ github\.com[:/]([^/]+/[^/]+)$ ]]; then
        printf '%s\n' "${BASH_REMATCH[1]}"
        return 0
    fi
    printf '%s\n' "minge0n/pigeon"
}

if [[ -z "$REPO" ]]; then
    REPO="$(detect_repo)"
fi

HEAD_SHA="$(git rev-parse --verify "${HEAD_REF}^{commit}" 2>/dev/null)" ||
    fail "Could not resolve commit for --head $HEAD_REF."

if [[ -z "$VERSION" ]]; then
    VERSION="$("$SCRIPT_DIR/release-version.sh" "$CHANNEL")"
fi

if [[ -z "$CURR_REF" ]]; then
    if [[ "$CHANNEL" == alpha ]]; then
        CURR_REF="alpha-${VERSION}"
    else
        CURR_REF="v${VERSION}"
    fi
fi

HIGHLIGHTS_FILE="${REPO_ROOT}/docs/releases/${VERSION}.txt"
curated_highlights=()
if [[ -f "$HIGHLIGHTS_FILE" && -s "$HIGHLIGHTS_FILE" ]]; then
    while IFS= read -r raw_hl || [[ -n "$raw_hl" ]]; do
        raw_hl="${raw_hl%$'\r'}"
        [[ -n "${raw_hl//[[:space:]]/}" ]] || continue
        [[ "$raw_hl" == \#* ]] && continue
        if [[ "$raw_hl" == "• "* ]]; then
            curated_highlights+=("${raw_hl#• }")
        elif [[ "$raw_hl" == "- "* ]]; then
            curated_highlights+=("${raw_hl#- }")
        else
            curated_highlights+=("$raw_hl")
        fi
    done < "$HIGHLIGHTS_FILE"
fi

BEST_SHA=""
BEST_DIST=""
BEST_LABEL=""
BEST_REF=""
BEST_PRIORITY=0

consider_candidate() {
    local raw_sha="$1"
    local label="$2"
    local ref="$3"
    local priority="$4"

    [[ -n "$raw_sha" ]] || return 0
    local resolved
    resolved="$(git rev-parse --verify "${raw_sha}^{commit}" 2>/dev/null)" || return 0
    [[ "$resolved" != "$HEAD_SHA" ]] || return 0
    git merge-base --is-ancestor "$resolved" "$HEAD_SHA" 2>/dev/null || return 0

    local dist
    dist="$(git rev-list --count "${resolved}..${HEAD_SHA}")"

    if [[ -z "$BEST_SHA" ]] \
        || (( dist < BEST_DIST )) \
        || { (( dist == BEST_DIST )) && (( priority > BEST_PRIORITY )); }; then
        BEST_SHA="$resolved"
        BEST_DIST="$dist"
        BEST_LABEL="$label"
        BEST_REF="$ref"
        BEST_PRIORITY="$priority"
    fi
}

label_from_alpha_title() {
    local title="$1"
    local re_latest='\(Latest: ([^)]+)\)'
    local re_pigeon='^Pigeon (.+)$'
    if [[ "$title" =~ $re_latest ]]; then
        printf '%s\n' "${BASH_REMATCH[1]}"
    elif [[ "$title" =~ $re_pigeon ]]; then
        printf '%s\n' "${BASH_REMATCH[1]}"
    fi
}

discover_from_github_releases() {
    [[ "$OFFLINE" != 1 ]] || return 0
    command -v gh >/dev/null 2>&1 || return 0
    [[ -n "$REPO" ]] || return 0

    local jq_filter
    jq_filter='.[] | select(.draft == false) | [
      .tag_name,
      (.name // ""),
      (.target_commitish // ""),
      ((.body // "") | ((split("\n") | map(sub("\r$"; "")) | map(select(test("^<!-- pigeon-release-sha: [0-9a-f]{40} -->$")) | capture("^<!-- pigeon-release-sha: (?<v>[0-9a-f]{40}) -->$").v) | last) // (if test("Built from commit [0-9a-f]{40}\\.") then capture("Built from commit (?<v>[0-9a-f]{40})\\.").v else "" end))),
      ((.body // "") | split("\n") | map(sub("\r$"; "")) | map(select(test("^<!-- pigeon-release-version: [^ \\t]+ -->$")) | capture("^<!-- pigeon-release-version: (?<v>[^ \\t]+) -->$").v) | last // "")
    ] | join("\u001f")'

    local releases_tsv=""
    releases_tsv="$(gh api "repos/$REPO/releases?per_page=50" --jq "$jq_filter" 2>/dev/null || true)"
    [[ -n "$releases_tsv" ]] || return 0

    local us=$'\x1f'
    local line tag name target body_sha body_version sha label ref priority short_sha
    while IFS= read -r line; do
        [[ -n "$line" ]] || continue
        IFS="$us" read -r tag name target body_sha body_version <<< "$line"

        if [[ "$CHANNEL" == stable ]]; then
            [[ "$tag" == v* && "$tag" != "v${VERSION}" && "$tag" != *-* ]] || continue
        else
            [[ "$tag" != "alpha-${VERSION}" && "$tag" != "v${VERSION}" ]] || continue
            [[ "$tag" == alpha || "$tag" == alpha-* || "$tag" == v* ]] || continue
        fi

        sha="$body_sha"
        if [[ -z "$sha" && "$tag" != alpha ]]; then
            sha="$(git rev-parse --verify "refs/tags/${tag}^{commit}" 2>/dev/null || true)"
        fi
        if [[ -z "$sha" && "$tag" == alpha ]]; then
            sha="$(gh api "repos/$REPO/git/ref/tags/alpha" --jq '.object.sha' 2>/dev/null || true)"
        fi
        if [[ -z "$sha" && "$target" =~ ^[0-9a-f]{40}$ ]]; then
            sha="$target"
        fi
        [[ -n "$sha" ]] || continue

        label="$body_version"
        if [[ -z "$label" ]]; then
            if [[ "$tag" == alpha-* ]]; then
                label="${tag#alpha-}"
            elif [[ "$tag" == v* ]]; then
                label="$tag"
            else
                label="$(label_from_alpha_title "$name")"
            fi
        fi

        short_sha="$(git rev-parse --short "$sha" 2>/dev/null || printf '%s' "${sha:0:7}")"
        if [[ -z "$label" ]]; then
            label="$short_sha"
        fi

        if [[ "$tag" == alpha-* || "$tag" == v* ]]; then
            ref="$tag"
            priority=3
        elif [[ -n "$body_sha" ]]; then
            ref="$short_sha"
            priority=2
        else
            ref="$short_sha"
            priority=1
        fi

        consider_candidate "$sha" "$label" "$ref" "$priority"
    done <<< "$releases_tsv"
}

discover_from_git_tags() {
    local tag sha
    if [[ "$CHANNEL" == stable ]]; then
        while IFS= read -r tag; do
            [[ -n "$tag" && "$tag" != "v${VERSION}" && "$tag" != *-* ]] || continue
            sha="$(git rev-parse --verify "refs/tags/${tag}^{commit}" 2>/dev/null || true)"
            consider_candidate "$sha" "$tag" "$tag" 3
        done < <(git tag --merged "$HEAD_SHA" --list 'v*')

        if [[ -z "$BEST_SHA" ]]; then
            while IFS= read -r tag; do
                [[ -n "$tag" && "$tag" != "v${VERSION}" ]] || continue
                sha="$(git rev-parse --verify "refs/tags/${tag}^{commit}" 2>/dev/null || true)"
                consider_candidate "$sha" "$tag" "$tag" 2
            done < <(git tag --merged "$HEAD_SHA" --list 'v*')
        fi
        return 0
    fi

    while IFS= read -r tag; do
        [[ -n "$tag" && "$tag" != "alpha-${VERSION}" && "$tag" != "v${VERSION}" ]] || continue
        sha="$(git rev-parse --verify "refs/tags/${tag}^{commit}" 2>/dev/null || true)"
        if [[ "$tag" == alpha-* ]]; then
            consider_candidate "$sha" "${tag#alpha-}" "$tag" 3
        else
            consider_candidate "$sha" "$tag" "$tag" 3
        fi
    done < <(git tag --merged "$HEAD_SHA" --list 'alpha-*' 'v*')
}

if [[ -n "$BASE_REV" ]]; then
    BEST_SHA="$(git rev-parse --verify "${BASE_REV}^{commit}" 2>/dev/null)" ||
        fail "Could not resolve commit for --base $BASE_REV."
    BEST_REF="$BASE_REV"
    BEST_LABEL="${BASE_LABEL:-$BASE_REV}"
else
    discover_from_github_releases
    discover_from_git_tags
fi

if [[ -n "$BEST_SHA" ]]; then
    LOG_RANGE="${BEST_SHA}..${HEAD_SHA}"
else
    LOG_RANGE="$HEAD_SHA"
fi

breaking_items=()
feat_items=()
fix_items=()
perf_items=()
refactor_items=()
docs_items=()
maintenance_items=()
other_items=()
plain_breaking_items=()
plain_feat_items=()
plain_fix_items=()
plain_perf_items=()
commit_count=0

re_conventional='^([a-zA-Z]+)(\(([^)]+)\))?(!)?:[[:space:]]+(.+)$'
re_breaking_footer='^BREAKING[ -]CHANGE:[[:space:]]*(.*)$'
us=$'\x1f'

escape_markdown_comments() {
    local text="$1"
    if [[ "$text" == *'<!--'* ]]; then
        printf '%s' "$text" | sed 's/<!--/\&lt;!--/g'
    else
        printf '%s' "$text"
    fi
}

format_plain_text() {
    local text="$1"
    text="${text//\`/}"
    if [[ "$text" =~ ^([a-z])(.*)$ ]]; then
        local first
        first="$(printf '%s' "${BASH_REMATCH[1]}" | tr '[:lower:]' '[:upper:]')"
        printf '%s%s' "$first" "${BASH_REMATCH[2]}"
    else
        printf '%s' "$text"
    fi
}

while IFS= read -r -d '' record; do
    [[ -n "$record" ]] || continue
    full_sha="${record%%"$us"*}"
    rest="${record#*"$us"}"
    short_sha="${rest%%"$us"*}"
    rest="${rest#*"$us"}"
    raw_subject="${rest%%"$us"*}"
    subject="$(escape_markdown_comments "$raw_subject")"
    body="${rest#*"$us"}"

    commit_count=$((commit_count + 1))

    commit_link="([\`${short_sha}\`](https://github.com/${REPO}/commit/${full_sha}))"
    is_breaking=0
    breaking_detail=""
    raw_breaking_detail=""

    while IFS= read -r body_line; do
        body_line="${body_line%$'\r'}"
        if [[ "$body_line" =~ $re_breaking_footer ]]; then
            is_breaking=1
            if [[ -z "$raw_breaking_detail" && -n "${BASH_REMATCH[1]}" ]]; then
                raw_breaking_detail="${BASH_REMATCH[1]}"
                breaking_detail="$(escape_markdown_comments "$raw_breaking_detail")"
            fi
        fi
    done <<< "$body"

    if [[ "$raw_subject" =~ $re_conventional ]]; then
        raw_type="${BASH_REMATCH[1]}"
        scope="${BASH_REMATCH[3]}"
        bang="${BASH_REMATCH[4]}"
        raw_desc="${BASH_REMATCH[5]}"
        desc="$(escape_markdown_comments "$raw_desc")"
        commit_type="$(printf '%s' "$raw_type" | tr '[:upper:]' '[:lower:]')"
        scope_lower="$(printf '%s' "$scope" | tr '[:upper:]' '[:lower:]')"
        plain_line="• $(format_plain_text "$raw_desc")"
        include_in_plain=1
        if [[ "$scope_lower" == "release" || "$scope_lower" == "ci" ]]; then
            include_in_plain=0
        fi

        if [[ -n "$bang" ]]; then
            is_breaking=1
        fi

        if [[ -n "$scope" ]]; then
            bullet="- **${scope}**: ${desc}"
        else
            bullet="- ${desc}"
        fi

        if [[ "$is_breaking" == 1 ]]; then
            if [[ -n "$breaking_detail" && "$breaking_detail" != "$desc" ]]; then
                bullet="${bullet} — ${breaking_detail}"
                plain_line="${plain_line} — ${raw_breaking_detail//\`/}"
            fi
            breaking_items+=("${bullet} ${commit_link}")
            plain_breaking_items+=("${plain_line}")
        else
            case "$commit_type" in
                feat)
                    feat_items+=("${bullet} ${commit_link}")
                    if [[ "$include_in_plain" == 1 ]]; then
                        plain_feat_items+=("${plain_line}")
                    fi
                    ;;
                fix)
                    fix_items+=("${bullet} ${commit_link}")
                    if [[ "$include_in_plain" == 1 ]]; then
                        plain_fix_items+=("${plain_line}")
                    fi
                    ;;
                perf)
                    perf_items+=("${bullet} ${commit_link}")
                    if [[ "$include_in_plain" == 1 ]]; then
                        plain_perf_items+=("${plain_line}")
                    fi
                    ;;
                refactor) refactor_items+=("${bullet} ${commit_link}") ;;
                docs) docs_items+=("${bullet} ${commit_link}") ;;
                test|build|ci|chore|style|revert) maintenance_items+=("${bullet} ${commit_link}") ;;
                *) other_items+=("- ${subject} ${commit_link}") ;;
            esac
        fi
    else
        bullet="- ${subject}"
        if [[ "$is_breaking" == 1 ]]; then
            plain_line="• $(format_plain_text "$raw_subject")"
            if [[ -n "$breaking_detail" && "$breaking_detail" != "$subject" ]]; then
                bullet="${bullet} — ${breaking_detail}"
                plain_line="${plain_line} — ${raw_breaking_detail//\`/}"
            fi
            breaking_items+=("${bullet} ${commit_link}")
            plain_breaking_items+=("${plain_line}")
        else
            other_items+=("${bullet} ${commit_link}")
        fi
    fi
done < <(git log -z --reverse --format="%H%x1f%h%x1f%s%x1f%b" "$LOG_RANGE")

emit_section() {
    local heading="$1"
    shift
    [[ $# -gt 0 ]] || return 0
    printf '\n### %s\n\n' "$heading"
    local item
    for item in "$@"; do
        printf '%s\n' "$item"
    done
}

render_notes() {
    if [[ ${#curated_highlights[@]} -gt 0 ]]; then
        printf '### Highlights\n\n'
        local hl
        for hl in "${curated_highlights[@]}"; do
            printf -- '- %s\n' "$(escape_markdown_comments "$hl")"
        done
        if [[ "$CHANNEL" == stable ]]; then
            printf "\n> Want rolling pre-release builds after \`%s\`? Choose the **Alpha** update channel in **Settings → General**.\n" "$VERSION"
        fi
        printf '\n---\n\n'
    fi

    local count_word="commits"
    if [[ "$commit_count" == 1 ]]; then
        count_word="commit"
    fi

    if [[ -n "$BEST_SHA" ]]; then
        local compare_url="https://github.com/${REPO}/compare/${BEST_REF}...${CURR_REF}"
        printf "%s %s since \`%s\` (\`%s\` -> \`%s\`, [compare](%s)).\n" \
            "$commit_count" "$count_word" "$BEST_LABEL" "$BEST_LABEL" "$VERSION" "$compare_url"
    else
        printf "%s %s in \`%s\`.\n" "$commit_count" "$count_word" "$VERSION"
    fi

    emit_section "Breaking Changes" ${breaking_items[@]+"${breaking_items[@]}"}
    emit_section "Features" ${feat_items[@]+"${feat_items[@]}"}
    emit_section "Bug Fixes" ${fix_items[@]+"${fix_items[@]}"}
    emit_section "Performance" ${perf_items[@]+"${perf_items[@]}"}
    emit_section "Refactoring" ${refactor_items[@]+"${refactor_items[@]}"}
    emit_section "Documentation" ${docs_items[@]+"${docs_items[@]}"}
    emit_section "Tests, Build & CI" ${maintenance_items[@]+"${maintenance_items[@]}"}
    emit_section "Other Changes" ${other_items[@]+"${other_items[@]}"}

    if [[ -n "$BEST_SHA" ]]; then
        printf '\n**Full Changelog**: https://github.com/%s/compare/%s...%s\n' \
            "$REPO" "$BEST_REF" "$CURR_REF"
    fi

    printf '\n<!-- pigeon-release-version: %s -->\n' "$VERSION"
    printf '<!-- pigeon-release-sha: %s -->\n' "$HEAD_SHA"
}

render_plain_notes() {
    if [[ ${#curated_highlights[@]} -gt 0 ]]; then
        local hl
        for hl in "${curated_highlights[@]}"; do
            printf '• %s\n' "$hl"
        done
        return 0
    fi

    local emitted=0
    local item
    for item in \
        ${plain_breaking_items[@]+"${plain_breaking_items[@]}"} \
        ${plain_feat_items[@]+"${plain_feat_items[@]}"} \
        ${plain_fix_items[@]+"${plain_fix_items[@]}"} \
        ${plain_perf_items[@]+"${plain_perf_items[@]}"}; do
        printf '%s\n' "$item"
        emitted=1
    done
    if [[ "$emitted" == 0 ]]; then
        printf 'Bug fixes and performance improvements.\n'
    fi
}

if [[ -n "$OUT_FILE" ]]; then
    render_notes > "$OUT_FILE"
else
    render_notes
fi

if [[ -n "$PLAIN_OUT_FILE" ]]; then
    render_plain_notes > "$PLAIN_OUT_FILE"
fi

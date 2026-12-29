#!/usr/bin/env bash
set -euo pipefail

# Grandfathers pre-policy commits up through 8d03175 (root "Pigeon 0.0.1" and >72-char header).
readonly BASELINE_COMMIT="8d03175c176cd3cbcb55ed8c348a9e0597f15514"
readonly MAX_HEADER_LEN=72
readonly MIN_DESC_LEN=3

usage() {
    cat <<'EOF'
Usage:
  ./scripts/check-commit-msg.sh --file <MSG_FILE>
  ./scripts/check-commit-msg.sh <MSG_FILE>
  ./scripts/check-commit-msg.sh --range <REV_RANGE>
  ./scripts/check-commit-msg.sh --since-baseline

Validates commit messages against Pigeon's Conventional Commits 1.0.0 rules.
EOF
}

print_failure() {
    local target="$1"
    local header="$2"
    shift 2
    {
        echo "Commit message lint failed ($target):"
        echo "  Header: ${header:-<empty>}"
        local reason
        for reason in "$@"; do
            echo "  - $reason"
        done
        echo ""
        echo "Expected format: <type>(<optional-scope>)<!?>: <description>"
        echo "Allowed types: feat, fix, refactor, perf, test, docs, build, ci, chore, style, revert"
        echo "Examples:"
        echo "  feat(calendar): add work-week toggle"
        echo "  fix(imap)!: handle EUC-KR selective part decoding"
        echo "  docs: document atomic Conventional Commits rules"
    } >&2
}

is_git_merge_header() {
    local header="$1"
    local re_branch="^Merge branch '.+'( into .+)?$"
    local re_remote="^Merge remote-tracking branch '.+'( into .+)?$"
    local re_pr="^Merge pull request #[0-9]+ from .+$"
    local re_tag="^Merge tag '.+'( into .+)?$"
    local re_gh_merge="^Merge [0-9a-f]{7,40} into [0-9a-f]{7,40}$"

    [[ "$header" =~ $re_branch ]] \
        || [[ "$header" =~ $re_remote ]] \
        || [[ "$header" =~ $re_pr ]] \
        || [[ "$header" =~ $re_tag ]] \
        || [[ "$header" =~ $re_gh_merge ]]
}

validate_message() {
    local target="$1"
    local header="$2"
    local line2="$3"
    local has_body="$4"
    local reasons=()
    local re_blank='^[[:space:]]*$'

    if [[ -z "$header" || "$header" =~ $re_blank ]]; then
        print_failure "$target" "$header" "commit message is empty"
        return 1
    fi

    if [[ "$has_body" == "1" && ! "$line2" =~ $re_blank ]]; then
        reasons+=("line 2 must be blank before the commit body or footer")
    fi

    if is_git_merge_header "$header"; then
        if [[ "${#reasons[@]}" -gt 0 ]]; then
            print_failure "$target" "$header" "${reasons[@]}"
            return 1
        fi
        return 0
    fi

    if [[ "${#header}" -gt "$MAX_HEADER_LEN" ]]; then
        reasons+=("header is ${#header} characters (maximum is ${MAX_HEADER_LEN})")
    fi

    local re_structure='^([A-Za-z][A-Za-z0-9_-]*)(\(([^)]*)\))?(!)?:(.*)$'
    if [[ ! "$header" =~ $re_structure ]]; then
        reasons+=("header must follow Conventional Commits format: <type>(<optional-scope>)<!?>: <description>")
        print_failure "$target" "$header" "${reasons[@]}"
        return 1
    fi

    local commit_type="${BASH_REMATCH[1]}"
    local scope_group="${BASH_REMATCH[2]}"
    local scope="${BASH_REMATCH[3]}"
    local after_colon="${BASH_REMATCH[5]}"

    case "$commit_type" in
        feat|fix|refactor|perf|test|docs|build|ci|chore|style|revert)
            ;;
        *)
            reasons+=("unknown or invalid commit type '$commit_type' (allowed: feat, fix, refactor, perf, test, docs, build, ci, chore, style, revert)")
            ;;
    esac

    if [[ -n "$scope_group" ]]; then
        local re_scope='^[a-z0-9][a-z0-9._/-]*$'
        if [[ ! "$scope" =~ $re_scope ]]; then
            reasons+=("invalid scope '$scope' (must match lowercase [a-z0-9][a-z0-9._/-]*)")
        fi
    fi

    local re_after_colon='^ [^[:space:]]'
    if [[ ! "$after_colon" =~ $re_after_colon ]]; then
        reasons+=("header must have a single space after ':' followed by a description")
    else
        local desc="${after_colon# }"
        local re_trailing_ws='[[:space:]]$'
        if [[ "$desc" =~ $re_trailing_ws ]]; then
            reasons+=("description must not have trailing whitespace")
        fi
        if [[ "${#desc}" -lt "$MIN_DESC_LEN" ]]; then
            reasons+=("description is too short (minimum ${MIN_DESC_LEN} characters)")
        fi
        if [[ "$desc" == *. ]]; then
            reasons+=("description must not end with a period")
        fi

        local re_lower_or_digit='^[a-z0-9]'
        local re_acronym='^[A-Z]{2,}'
        local re_camel='^[A-Z][a-z]+[A-Z]'
        if [[ ! "$desc" =~ $re_lower_or_digit && ! "$desc" =~ $re_acronym && ! "$desc" =~ $re_camel ]]; then
            reasons+=("description must start with lowercase ASCII (or an acronym/proper noun like IMAP, OAuth, GPUI, SQLite)")
        fi

        local desc_lower
        desc_lower="$(printf '%s' "$desc" | tr '[:upper:]' '[:lower:]')"
        local re_wip='^wip($|[[:space:][:punct:]])'
        local re_vague='^(fix|fixes|fixed|update|updates|updated|change|changes|changed|stuff|temp|tmp|misc|todo|test|testing|asdf|minor|more|work|working|commit|save|checkpoint|initial|first commit|cleanup|clean up|foo|bar|baz)$'
        if [[ "$desc_lower" =~ $re_wip || "$desc_lower" =~ $re_vague ]]; then
            reasons+=("description '$desc' is a vague placeholder; summarize the specific change in imperative mood")
        fi
    fi

    if [[ "${#reasons[@]}" -gt 0 ]]; then
        print_failure "$target" "$header" "${reasons[@]}"
        return 1
    fi
    return 0
}

validate_file() {
    local msg_file="$1"
    if [[ ! -r "$msg_file" ]]; then
        echo "Commit message file not readable: $msg_file" >&2
        return 2
    fi

    local raw_lines=()
    local re_scissors='^# -+ >8 -+'
    local line
    while IFS= read -r line || [[ -n "$line" ]]; do
        line="${line%$'\r'}"
        if [[ "$line" =~ $re_scissors ]]; then
            break
        fi
        if [[ "$line" == \#* ]]; then
            continue
        fi
        raw_lines+=("$line")
    done < "$msg_file"

    local re_blank='^[[:space:]]*$'
    local start=0
    local total="${#raw_lines[@]}"
    while [[ "$start" -lt "$total" && "${raw_lines[$start]}" =~ $re_blank ]]; do
        start=$((start + 1))
    done

    local end="$total"
    while [[ "$end" -gt "$start" && "${raw_lines[$((end - 1))]}" =~ $re_blank ]]; do
        end=$((end - 1))
    done

    local count=$((end - start))
    if [[ "$count" -eq 0 ]]; then
        validate_message "$msg_file" "" "" "0"
        return $?
    fi

    local header="${raw_lines[$start]}"
    local line2=""
    local has_body="0"
    if [[ "$count" -gt 1 ]]; then
        line2="${raw_lines[$((start + 1))]}"
        has_body="1"
    fi

    validate_message "$msg_file" "$header" "$line2" "$has_body"
}

validate_commit() {
    local sha="$1"
    local short_sha="${sha:0:12}"
    local msg
    msg="$(git show -s --format=%B "$sha")"
    local raw_lines=()
    local line
    if [[ -n "$msg" ]]; then
        local rest="$msg"
        while :; do
            if [[ "$rest" == *$'\n'* ]]; then
                line="${rest%%$'\n'*}"
                rest="${rest#*$'\n'}"
                raw_lines+=("${line%$'\r'}")
            else
                raw_lines+=("${rest%$'\r'}")
                break
            fi
        done
    fi

    local re_blank='^[[:space:]]*$'
    local end="${#raw_lines[@]}"
    while [[ "$end" -gt 0 && "${raw_lines[$((end - 1))]}" =~ $re_blank ]]; do
        end=$((end - 1))
    done

    if [[ "$end" -eq 0 ]]; then
        validate_message "commit $short_sha" "" "" "0"
        return $?
    fi

    local header="${raw_lines[0]}"
    local line2=""
    local has_body="0"
    if [[ "$end" -gt 1 ]]; then
        line2="${raw_lines[1]}"
        has_body="1"
    fi

    validate_message "commit $short_sha" "$header" "$line2" "$has_body"
}

validate_range() {
    local range="$1"
    local rev_output
    if ! rev_output="$(git rev-list --reverse "$range" 2>&1)"; then
        echo "Failed to resolve git revision range '$range': $rev_output" >&2
        return 2
    fi

    local checked=0
    local failures=0
    local sha
    while IFS= read -r sha; do
        [[ -z "$sha" ]] && continue
        checked=$((checked + 1))
        if ! validate_commit "$sha"; then
            failures=$((failures + 1))
        fi
    done <<< "$rev_output"

    if [[ "$failures" -gt 0 ]]; then
        echo "Commit message lint failed for $failures of $checked commit(s) in $range." >&2
        return 1
    fi

    echo "Commit message lint passed ($checked commit(s) checked in $range)."
    return 0
}

resolve_baseline_range() {
    if git merge-base --is-ancestor "$BASELINE_COMMIT" HEAD 2>/dev/null; then
        printf '%s..HEAD\n' "$BASELINE_COMMIT"
        return 0
    fi

    if [[ "$(git rev-parse --is-shallow-repository 2>/dev/null || echo false)" == "true" ]]; then
        echo "Commit message lint requires full git history to reach baseline $BASELINE_COMMIT (use fetch-depth: 0)." >&2
        return 1
    fi

    printf 'HEAD\n'
}

MODE=""
TARGET=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --file)
            if [[ $# -lt 2 ]]; then
                echo "Missing argument for --file" >&2
                usage >&2
                exit 2
            fi
            MODE="file"
            TARGET="$2"
            shift 2
            ;;
        --range)
            if [[ $# -lt 2 ]]; then
                echo "Missing argument for --range" >&2
                usage >&2
                exit 2
            fi
            MODE="range"
            TARGET="$2"
            shift 2
            ;;
        --since-baseline)
            MODE="baseline"
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        -*)
            echo "Unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
        *)
            if [[ -n "$MODE" ]]; then
                echo "Unexpected argument: $1" >&2
                usage >&2
                exit 2
            fi
            MODE="file"
            TARGET="$1"
            shift
            ;;
    esac
done

case "$MODE" in
    file)
        validate_file "$TARGET"
        ;;
    range)
        validate_range "$TARGET"
        ;;
    baseline)
        RANGE="$(resolve_baseline_range)"
        validate_range "$RANGE"
        ;;
    *)
        usage >&2
        exit 2
        ;;
esac

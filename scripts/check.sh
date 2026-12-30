#!/usr/bin/env bash
set -euo pipefail

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-8}"
export NEXTEST_TEST_THREADS="${NEXTEST_TEST_THREADS:-8}"
export RUST_TEST_THREADS="${RUST_TEST_THREADS:-8}"

MODE="full"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --pre-commit)
            MODE="pre-commit"
            shift
            ;;
        -h|--help)
            cat <<'EOF'
Usage: ./scripts/check.sh [--pre-commit]

Runs Pigeon workspace verification gates.
  --pre-commit  Fast gate: rustfmt, clippy -D warnings, Noon house-rules lint
                tests, commit message lint, and spec-graph validation.
  (default)     Full gate: all --pre-commit checks plus workspace tests
                (via cargo-nextest when installed, with cargo test fallback).
EOF
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            echo "Usage: ./scripts/check.sh [--pre-commit]" >&2
            exit 2
            ;;
    esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

if [[ -d "$REPO_ROOT/.githooks" ]] && git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    CURRENT_HOOKS_PATH="$(git config --get core.hooksPath 2>/dev/null || true)"
    if [[ -z "$CURRENT_HOOKS_PATH" ]]; then
        git config core.hooksPath .githooks
        echo "==> Configured git core.hooksPath=.githooks"
    fi
fi

run_step() {
    local label="$1"
    shift
    echo "==> $label"
    "$@"
}

export PIGEON_QA_BACKGROUND="${PIGEON_QA_BACKGROUND:-1}"

run_step "rustfmt" cargo fmt --all -- --check
run_step "workspace clippy" cargo clippy --workspace --all-targets --locked -- -D warnings
if [[ "$MODE" == "pre-commit" ]]; then
    run_step "noon house-rules lint" cargo test --workspace \
        --test house_rules_lint \
        --test noon_house_rules_gate \
        --locked
fi
run_step "commit message lint" "$SCRIPT_DIR/check-commit-msg.sh" --since-baseline

SPEC_GRAPH_BIN=""
if command -v spec-graph >/dev/null 2>&1; then
    SPEC_GRAPH_BIN="$(command -v spec-graph)"
elif [[ -x "$HOME/.local/bin/spec-graph" ]]; then
    SPEC_GRAPH_BIN="$HOME/.local/bin/spec-graph"
fi

if [[ -d ".spec-graph" && -n "$SPEC_GRAPH_BIN" ]]; then
    run_step "spec-graph validate" "$SPEC_GRAPH_BIN" validate --layer all
    run_step "spec-graph doctor" "$SPEC_GRAPH_BIN" doctor
elif [[ -d ".spec-graph" ]]; then
    echo "==> spec-graph not found on PATH or ~/.local/bin/spec-graph; skipping"
fi

if [[ "$MODE" == "full" ]]; then
    if cargo nextest --version >/dev/null 2>&1; then
        run_step "workspace tests (nextest)" cargo nextest run --workspace --locked
        if [[ "$(uname -s)" == "Darwin" ]]; then
            run_step "macos main-thread harness tests" cargo test --workspace \
                --test webview_sandbox \
                --test painted_colors \
                --test attachment_names \
                --test hidden_app_toast \
                --test platform_text_rendering \
                --locked
        else
            echo "==> Skipping macOS-only harnesses (attachment_names, webview_sandbox) on $(uname -s)"
            run_step "headless main-thread harness tests" cargo test --workspace \
                --test painted_colors \
                --test hidden_app_toast \
                --test platform_text_rendering \
                --locked
        fi
        run_step "workspace doc-tests" cargo test --workspace --doc --locked
    else
        run_step "workspace tests" cargo test --workspace --locked
    fi
fi

echo "All checks passed ($MODE)."

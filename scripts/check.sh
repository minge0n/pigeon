#!/usr/bin/env bash
set -euo pipefail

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
  --pre-commit  Fast gate: rustfmt, storybook check, clippy -D warnings,
                Noon house-rules lint tests, commit message lint, and
                spec-graph validation.
  (default)     Full gate: all --pre-commit checks plus `cargo test --workspace`.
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

run_step() {
    local label="$1"
    shift
    echo "==> $label"
    "$@"
}

run_step "rustfmt" cargo fmt --all -- --check
run_step "noon storybook check" cargo check --example storybook -p noon
run_step "workspace clippy" cargo clippy --workspace --all-targets -- -D warnings
run_step "noon house-rules lint" cargo test -p noon --test house_rules_lint
run_step "pigeon-ui noon house-rules gate" cargo test -p pigeon-ui --test noon_house_rules_gate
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
    run_step "workspace tests" cargo test --workspace
fi

echo "All checks passed ($MODE)."

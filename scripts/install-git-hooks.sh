#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(git rev-parse --show-toplevel)"
git -C "$REPO_ROOT" config core.hooksPath .githooks
chmod +x \
    "$REPO_ROOT/.githooks/pre-commit" \
    "$REPO_ROOT/.githooks/pre-push" \
    "$REPO_ROOT/.githooks/commit-msg" \
    "$REPO_ROOT/scripts/check.sh" \
    "$REPO_ROOT/scripts/check-commit-msg.sh"
echo "Configured git core.hooksPath=.githooks in $REPO_ROOT"

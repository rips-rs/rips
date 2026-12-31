#!/bin/bash
# Install RIPS git hooks
#
# Usage: ./scripts/install-hooks.sh

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
HOOKS_DIR="$REPO_ROOT/.git/hooks"

echo "Installing RIPS git hooks..."

# Install pre-commit hook
if [ -f "$HOOKS_DIR/pre-commit" ]; then
    echo "  Backing up existing pre-commit hook to pre-commit.bak"
    mv "$HOOKS_DIR/pre-commit" "$HOOKS_DIR/pre-commit.bak"
fi

cp "$SCRIPT_DIR/pre-commit" "$HOOKS_DIR/pre-commit"
chmod +x "$HOOKS_DIR/pre-commit"
echo "  Installed pre-commit hook"

# Install pre-push hook
if [ -f "$HOOKS_DIR/pre-push" ]; then
    echo "  Backing up existing pre-push hook to pre-push.bak"
    mv "$HOOKS_DIR/pre-push" "$HOOKS_DIR/pre-push.bak"
fi

cp "$SCRIPT_DIR/pre-push" "$HOOKS_DIR/pre-push"
chmod +x "$HOOKS_DIR/pre-push"
echo "  Installed pre-push hook"

echo ""
echo "Git hooks installed successfully!"
echo ""
echo "The pre-commit hook will:"
echo "  - Block commits containing .env files"
echo "  - Block commits containing private keys"
echo "  - Warn about potential hardcoded secrets"
echo ""
echo "The pre-push hook will:"
echo "  - Run cargo audit (dependency vulnerability scan)"
echo "  - Run engine integration tests"
echo ""
echo "To bypass (use with caution): git commit/push --no-verify"

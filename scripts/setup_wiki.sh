#!/usr/bin/env bash

set -euo pipefail

# Ensure the script is run from the workspace root
if [ ! -f "Cargo.toml" ]; then
    echo "Error: Please run this script from the root of the RIPS repository." >&2
    exit 1
fi

# Dynamically detect git origin to construct the wiki clone URL
ORIGIN_URL=$(git remote get-url origin 2>/dev/null || echo "")
if [[ "$ORIGIN_URL" == *".git" ]]; then
    DEFAULT_WIKI_URL="${ORIGIN_URL%.git}.wiki.git"
else
    DEFAULT_WIKI_URL="git@github.com:rips-rs/rips.wiki.git"
fi

WIKI_URL="${1:-$DEFAULT_WIKI_URL}"
WIKI_DIR=".wiki"
TEMPLATE_DIR="docs/wiki_templates"

echo "=== RIPS GitHub Wiki Setup ==="
echo "Target Wiki Git URL: $WIKI_URL"
echo "Target Local Directory: $WIKI_DIR/"
echo ""

# 1. Check if .wiki directory already exists
if [ -d "$WIKI_DIR" ]; then
    echo "Warning: The '$WIKI_DIR' directory already exists."
    if [ -d "$WIKI_DIR/.git" ]; then
        echo "It is already initialized as a Git repository."
    else
        echo "It is NOT a Git repository."
    fi
    read -p "Do you want to backup the existing '$WIKI_DIR' and re-clone? [y/N] " -n 1 -r
    echo ""
    if [[ $REPLY =~ ^[Yy]$ ]]; then
        BACKUP_DIR="${WIKI_DIR}_backup_$(date +%Y%m%d%H%M%S)"
        echo "Backing up existing directory to '$BACKUP_DIR'..."
        mv "$WIKI_DIR" "$BACKUP_DIR"
    else
        echo "Aborting setup to prevent overwriting existing files."
        exit 0
    fi
fi

# 2. Clone the Wiki repository
echo "Cloning the GitHub Wiki repository..."
if ! git clone "$WIKI_URL" "$WIKI_DIR"; then
    echo ""
    echo "Error: Failed to clone the Wiki repository." >&2
    echo "Please ensure:" >&2
    echo "  1. You have created at least one page (e.g. Home) on the GitHub Wiki web UI (otherwise the git repository might not exist yet)." >&2
    echo "  2. You have correct SSH/HTTPS credentials set up." >&2
    exit 1
fi

# 3. Copy templates to .wiki directory
echo "Copying initial templates from '$TEMPLATE_DIR' to '$WIKI_DIR'..."
cp -R "$TEMPLATE_DIR/"* "$WIKI_DIR/"

echo ""
echo "=== Success! ==="
echo "The wiki repository has been cloned and populated locally."
echo "You can now edit the files inside '$WIKI_DIR/'."
echo ""
echo "To publish your changes to GitHub Wiki, run:"
echo "  cd $WIKI_DIR"
echo "  git add ."
echo "  git commit -m \"Bootstrap initial wiki content\""
echo "  git push origin master"
echo ""

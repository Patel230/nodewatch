#!/bin/sh
# Install the repo's git hooks. Run once after cloning.
#   ./scripts/install-hooks.sh
set -eu
cd "$(dirname "$0")/.."
chmod +x .githooks/*
git config core.hooksPath .githooks
echo "hooks installed: core.hooksPath=.githooks"

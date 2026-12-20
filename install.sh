#!/usr/bin/env bash
# Install nodewatch from the latest GitHub Release (Linux).
# Usage: curl -fsSL https://raw.githubusercontent.com/Patel230/nodewatch/master/install.sh | sh
set -euo pipefail
REPO="Patel230/nodewatch"
BIN_DIR="${HOME}/.local/bin"
case "$(uname -m)" in
  x86_64) ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
  *) echo "unsupported arch: $(uname -m)" >&2; exit 1 ;;
esac
TARBALL="nodewatch-linux-$ARCH.tar.gz"
URL="https://github.com/$REPO/releases/latest/download/$TARBALL"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
curl -fsSL "$URL" -o "$TMP/$TARBALL"
tar -xzf "$TMP/$TARBALL" -C "$TMP"
mkdir -p "$BIN_DIR"
install -Dm755 "$TMP/nodewatch" "$BIN_DIR/nodewatch"
echo "installed nodewatch -> $BIN_DIR/nodewatch"
"$BIN_DIR/nodewatch" --version

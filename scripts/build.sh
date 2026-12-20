#!/usr/bin/env bash
# Local release build: Linux x86_64 + aarch64 (musl static).
# Darwin/Windows binaries are built by .github/workflows/release.yml on tag push.
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p dist
for target in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
  echo "== $target =="
  cargo build --release --target "$target"
  arch=$(echo "$target" | cut -d- -f1)
  tar -czf "dist/nodewatch-linux-$arch.tar.gz" -C "target/$target/release" nodewatch
done
(cd dist && sha256sum *.tar.gz > SHA256SUMS)
ls -lh dist/

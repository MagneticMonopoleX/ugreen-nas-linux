#!/usr/bin/env bash
set -euo pipefail

TAG="v0.42.0%402026-11-07_1794059289"
ARCH_RAW="$(uname -m)"
case "$ARCH_RAW" in
  x86_64|amd64) ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
  *)
    echo "Unsupported architecture: $ARCH_RAW" >&2
    exit 1
    ;;
esac

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="$ROOT_DIR/resources/bin"
OUT_GZ="$OUT_DIR/mpv.gz"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

ASSET="mpv-v0.42.0-anylinux-${ARCH}.AppImage"
URL="https://github.com/pkgforge-dev/mpv-AppImage/releases/download/${TAG}/${ASSET}"

mkdir -p "$OUT_DIR"
echo "Downloading portable mpv (${ARCH})..."
curl -fsSL "$URL" -o "${TMP_DIR}/${ASSET}"
chmod +x "${TMP_DIR}/${ASSET}"
"${TMP_DIR}/${ASSET}" --no-config --version </dev/null | head -n 3

gzip -9 -c "${TMP_DIR}/${ASSET}" > "$OUT_GZ"
echo "Bundled mpv written to $OUT_GZ ($(du -h "$OUT_GZ" | awk '{print $1}'))"

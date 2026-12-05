#!/usr/bin/env bash
set -euo pipefail

VERSION="v1.30.0"
ARCH_RAW="$(uname -m)"
case "$ARCH_RAW" in
  x86_64|amd64) ARCH="amd64" ;;
  aarch64|arm64) ARCH="arm64" ;;
  *)
    echo "Unsupported architecture: $ARCH_RAW" >&2
    exit 1
    ;;
esac

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="$ROOT_DIR/resources/bin"
OUT_GZ="$OUT_DIR/syncthing.gz"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

TARBALL="syncthing-linux-${ARCH}-${VERSION}.tar.gz"
BASE_URL="https://github.com/syncthing/syncthing/releases/download/${VERSION}"

mkdir -p "$OUT_DIR"
echo "Downloading Syncthing ${VERSION} (${ARCH})..."
curl -fsSL "${BASE_URL}/${TARBALL}" -o "${TMP_DIR}/${TARBALL}"
curl -fsSL "${BASE_URL}/sha256sum.txt.asc" -o "${TMP_DIR}/sha256sum.txt.asc"

EXPECTED_HASH="$(awk -v f="$TARBALL" '$2 == f { print $1 }' "${TMP_DIR}/sha256sum.txt.asc")"
ACTUAL_HASH="$(sha256sum "${TMP_DIR}/${TARBALL}" | awk '{ print $1 }')"

if [[ -z "$EXPECTED_HASH" || "$EXPECTED_HASH" != "$ACTUAL_HASH" ]]; then
  echo "SHA256 verification failed! expected=$EXPECTED_HASH actual=$ACTUAL_HASH" >&2
  exit 1
fi
echo "SHA256 verified: ${ACTUAL_HASH}"

tar -xzf "${TMP_DIR}/${TARBALL}" -C "$TMP_DIR"
BIN_PATH="$TMP_DIR/syncthing-linux-${ARCH}-${VERSION}/syncthing"
if [[ ! -f "$BIN_PATH" ]]; then
  echo "Extracted binary not found at $BIN_PATH" >&2
  exit 1
fi

gzip -9 -c "$BIN_PATH" > "$OUT_GZ"
echo "Bundled Syncthing written to $OUT_GZ ($(du -h "$OUT_GZ" | awk '{print $1}'))"

#!/bin/sh
set -eu

REPO="${RINGO_RELEASE_REPO:-SkylerLK510/Ringo}"
TAG="${RINGO_RELEASE_TAG:-latest}"
INSTALL_DIR="${RINGO_INSTALL_DIR:-$HOME/.local/bin}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "${OS}:${ARCH}" in
  Darwin:arm64|Darwin:aarch64) TARGET="aarch64-apple-darwin" ;;
  Darwin:x86_64)               TARGET="x86_64-apple-darwin" ;;
  Linux:x86_64|Linux:amd64)    TARGET="x86_64-unknown-linux-gnu" ;;
  Linux:aarch64|Linux:arm64)   TARGET="aarch64-unknown-linux-gnu" ;;
  *)
    echo "ringo install: unsupported platform ${OS}/${ARCH}" >&2
    exit 1
    ;;
esac

ASSET="ringo-${TARGET}.tar.gz"
BASE_URL="${RINGO_RELEASE_URL:-https://github.com/${REPO}/releases/download/${TAG}}"
TMPDIR="$(mktemp -d)"
trap 'rm -rf "$TMPDIR"' EXIT

echo "Downloading Ringo (${TARGET}) from ${BASE_URL}..."
curl -fsSL "${BASE_URL}/SHA256SUMS.txt" -o "${TMPDIR}/SHA256SUMS.txt"
curl -fsSL "${BASE_URL}/${ASSET}" -o "${TMPDIR}/${ASSET}"

EXPECTED="$(awk -v name="$ASSET" '$2 == name { print $1 }' "${TMPDIR}/SHA256SUMS.txt")"
if [ -z "$EXPECTED" ]; then
  echo "ringo install: ${ASSET} not listed in SHA256SUMS.txt" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum "${TMPDIR}/${ASSET}" | awk '{ print $1 }')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL="$(shasum -a 256 "${TMPDIR}/${ASSET}" | awk '{ print $1 }')"
else
  echo "ringo install: neither sha256sum nor shasum found" >&2
  exit 1
fi

if [ "$ACTUAL" != "$EXPECTED" ]; then
  echo "ringo install: SHA-256 mismatch for ${ASSET} (expected ${EXPECTED}, got ${ACTUAL})" >&2
  exit 1
fi

tar -xzf "${TMPDIR}/${ASSET}" -C "${TMPDIR}"
mkdir -p "${INSTALL_DIR}"
mv -f "${TMPDIR}/ringo" "${INSTALL_DIR}/ringo"
chmod 0755 "${INSTALL_DIR}/ringo"

echo "Installed ringo to ${INSTALL_DIR}/ringo (SHA-256 verified)."
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *) echo "Add ${INSTALL_DIR} to your PATH to run 'ringo' from anywhere." ;;
esac

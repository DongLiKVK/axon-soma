#!/usr/bin/env bash
# Axon Soma Unix Installer (macOS / Linux)
# Usage:
#   curl -fsSL https://github.com/DongLiKVK/axon-soma/releases/latest/download/install.sh | bash
# Optional env vars:
#   SOMA_VERSION     - Release tag (e.g. "v0.1.0") or "latest" (default: "latest")
#   SOMA_MIRROR_URL  - Base download directory override (replaces GitHub releases download URL)
#   SOMA_INSTALL_DIR - Target install directory (default: "${HOME}/.local/bin")

set -euo pipefail

REPO="DongLiKVK/axon-soma"
VERSION="${SOMA_VERSION:-latest}"
INSTALL_DIR="${SOMA_INSTALL_DIR:-${HOME}/.local/bin}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "${OS}" in
  Linux)
    case "${ARCH}" in
      x86_64|amd64) TARGET="x86_64-unknown-linux-gnu" ;;
      *) echo "Error: unsupported Linux CPU architecture '${ARCH}' (expected x86_64)." >&2; exit 1 ;;
    esac
    ;;
  Darwin)
    case "${ARCH}" in
      arm64|aarch64) TARGET="aarch64-apple-darwin" ;;
      x86_64|amd64)  TARGET="x86_64-apple-darwin" ;;
      *) echo "Error: unsupported macOS CPU architecture '${ARCH}'." >&2; exit 1 ;;
    esac
    ;;
  *)
    echo "Error: unsupported OS '${OS}'. Windows users should run packaging/install.ps1." >&2
    exit 1
    ;;
esac

if [[ -n "${SOMA_MIRROR_URL:-}" ]]; then
  BASE_URL="${SOMA_MIRROR_URL%/}"
elif [[ "${VERSION}" == "latest" ]]; then
  BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
  TAG="${VERSION}"
  if [[ "${TAG}" != v* ]]; then
    TAG="v${TAG}"
  fi
  BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/axon-soma-install.XXXXXX")"
cleanup() {
  rm -rf "${TMP_DIR}"
}
trap cleanup EXIT

sha256_file() {
  local file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "${file}" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "${file}" | awk '{print tolower($1)}'
  else
    echo "Error: neither sha256sum nor shasum is available; refusing unverified install." >&2
    exit 1
  fi
}

echo "Fetching SHA256SUMS.txt from ${BASE_URL} ..."
SUMS_PATH="${TMP_DIR}/SHA256SUMS.txt"
curl -fsSL "${BASE_URL}/SHA256SUMS.txt" -o "${SUMS_PATH}"

MATCH_LINE="$(grep -E "^[0-9a-fA-F]{64}[[:space:]]+\*?axon-soma-cli-.*-${TARGET}\.tar\.gz$" "${SUMS_PATH}" | head -n 1 || true)"
if [[ -z "${MATCH_LINE}" ]]; then
  echo "Error: could not find CLI archive for target '${TARGET}' in SHA256SUMS.txt." >&2
  exit 1
fi

EXPECTED_HASH="$(echo "${MATCH_LINE}" | awk '{print tolower($1)}')"
ARCHIVE_NAME="$(echo "${MATCH_LINE}" | awk '{sub(/^\*/, "", $2); print $2}')"

echo "Downloading ${ARCHIVE_NAME} ..."
ARCHIVE_PATH="${TMP_DIR}/${ARCHIVE_NAME}"
curl -fsSL "${BASE_URL}/${ARCHIVE_NAME}" -o "${ARCHIVE_PATH}"

ACTUAL_HASH="$(sha256_file "${ARCHIVE_PATH}")"
if [[ "${ACTUAL_HASH}" != "${EXPECTED_HASH}" ]]; then
  echo "Error: SHA-256 verification failed for ${ARCHIVE_NAME}! Expected ${EXPECTED_HASH}, got ${ACTUAL_HASH}." >&2
  exit 1
fi
echo "SHA-256 verified: ${ACTUAL_HASH}"

EXTRACT_DIR="${TMP_DIR}/extract"
mkdir -p "${EXTRACT_DIR}"
tar -xzf "${ARCHIVE_PATH}" -C "${EXTRACT_DIR}"

mkdir -p "${INSTALL_DIR}"
for BIN in soma soma-core soma-tui; do
  SRC="$(find "${EXTRACT_DIR}" -type f -name "${BIN}" | head -n 1 || true)"
  if [[ -z "${SRC}" ]]; then
    echo "Error: expected binary '${BIN}' not found inside ${ARCHIVE_NAME}." >&2
    exit 1
  fi
  install -m 0755 "${SRC}" "${INSTALL_DIR}/${BIN}"
done

if [[ ":${PATH}:" != *":${INSTALL_DIR}:"* ]]; then
  echo "Note: add '${INSTALL_DIR}' to your PATH (e.g. export PATH=\"${INSTALL_DIR}:\$PATH\")."
fi

echo "Verifying installation..."
"${INSTALL_DIR}/soma" version
echo "Installed Axon Soma into ${INSTALL_DIR} (https://axonsoma.com)."

#!/bin/sh
# Vibe Router installer — downloads a prebuilt binary from GitHub
# Releases, verifies its SHA-256 checksum, and installs it.
#
#   curl -fsSL https://raw.githubusercontent.com/ChukarAI/Vibe_Router/main/install.sh | sh
#
# Environment overrides:
#   VIBE_ROUTER_VERSION      version to install (default: latest release)
#   VIBE_ROUTER_INSTALL_DIR  install directory (default: ~/.local/bin)
#   VIBE_ROUTER_BASE_URL     release-asset base URL (default: GitHub Releases;
#                            override exists for mirrors and local testing)
set -eu

REPO="ChukarAI/Vibe_Router"

fail() { echo "install: $*" >&2; exit 1; }

# HOME may be unset (cron/systemd/container shells): under
# `set -u` the default expansion died with a bare
# "HOME: parameter not set". Name the remedy instead.
if [ -n "${VIBE_ROUTER_INSTALL_DIR:-}" ]; then
  INSTALL_DIR="$VIBE_ROUTER_INSTALL_DIR"
elif [ -n "${HOME:-}" ]; then
  INSTALL_DIR="$HOME/.local/bin"
else
  fail "HOME is not set; set VIBE_ROUTER_INSTALL_DIR to choose where to install"
fi

os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
  Linux)  os_part="unknown-linux-gnu" ;;
  Darwin) os_part="apple-darwin" ;;
  *) fail "unsupported OS '$os' — build from source instead (see README)" ;;
esac
case "$arch" in
  x86_64|amd64)  arch_part="x86_64" ;;
  arm64|aarch64) arch_part="aarch64" ;;
  *) fail "unsupported architecture '$arch' — build from source instead (see README)" ;;
esac
target="${arch_part}-${os_part}"

version="${VIBE_ROUTER_VERSION:-}"
if [ -z "$version" ]; then
  # Resolve "latest" from the redirect GitHub serves for /releases/latest.
  latest_url="$(curl -fsSLI -o /dev/null -w '%{url_effective}' \
    "https://github.com/${REPO}/releases/latest")" \
    || fail "could not resolve the latest release (no release published yet?)"
  version="${latest_url##*/v}"
  [ -n "$version" ] && [ "$version" != "$latest_url" ] \
    || fail "could not parse latest version from '$latest_url'"
fi
version="${version#v}"

base_url="${VIBE_ROUTER_BASE_URL:-https://github.com/${REPO}/releases/download/v${version}}"
archive="vibe-router-${version}-${target}.tar.gz"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM

echo "Downloading Vibe Router ${version} (${target})..."
curl -fsSL "${base_url}/${archive}" -o "${tmp}/${archive}" \
  || fail "download failed: ${base_url}/${archive}"
curl -fsSL "${base_url}/checksums.txt" -o "${tmp}/checksums.txt" \
  || fail "download failed: ${base_url}/checksums.txt"

expected="$(awk -v f="$archive" '$2 == f || $2 == "*" f {print $1}' "${tmp}/checksums.txt")"
[ -n "$expected" ] || fail "no checksum entry for ${archive} in checksums.txt"
if command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "${tmp}/${archive}" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
  actual="$(shasum -a 256 "${tmp}/${archive}" | awk '{print $1}')"
else
  fail "need sha256sum or shasum to verify the download"
fi
[ "$actual" = "$expected" ] \
  || fail "checksum mismatch for ${archive} (expected ${expected}, got ${actual}) — refusing to install"

tar -xzf "${tmp}/${archive}" -C "$tmp"
mkdir -p "$INSTALL_DIR"
install -m 0755 "${tmp}/vibe-router-${version}-${target}/vibe-router" \
  "${INSTALL_DIR}/vibe-router"

echo "Installed: ${INSTALL_DIR}/vibe-router"
"${INSTALL_DIR}/vibe-router" --version
case ":$PATH:" in
  *":${INSTALL_DIR}:"*) ;;
  *) echo "Note: ${INSTALL_DIR} is not on your PATH — add it, or run the binary by full path." ;;
esac
echo "Next: vibe-router serve   (dashboard at http://127.0.0.1:20128/)"

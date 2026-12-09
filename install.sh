#!/usr/bin/env bash
# Install or upgrade chaos from the latest GitHub release.
# Usage: curl -fsSL https://raw.githubusercontent.com/chao2hang/chaos/main/install.sh | sudo bash
set -Eeuo pipefail

REPO="chao2hang/chaos"
BASE_URL="https://github.com/${REPO}/releases/download"
USER_AGENT="chaos-installer"
VERSION=""
FORCE=0
DRY_RUN=0

usage() {
  cat <<'EOF'
Install or upgrade chaos from GitHub Releases.

Usage:
  install.sh [--version VERSION] [--force] [--dry-run] [--help]

Options:
  -v, --version VERSION  Install a specific version (with or without leading v)
  -f, --force            Reinstall even if the same version is already installed
      --dry-run           Print the selected package and actions without installing
  -h, --help             Show this help

Examples:
  curl -fsSL https://raw.githubusercontent.com/chao2hang/chaos/main/install.sh | sudo bash
  curl -fsSL https://raw.githubusercontent.com/chao2hang/chaos/main/install.sh | sudo bash -s -- --version 0.1.30
EOF
}

fail() { echo "error: $*" >&2; exit 1; }
log() { echo "==> $*"; }

while (($#)); do
  case "$1" in
    -v|--version)
      (($# >= 2)) || fail "--version requires a value"
      VERSION="${2#v}"
      shift 2
      ;;
    -f|--force) FORCE=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) fail "unknown option: $1 (use --help)" ;;
  esac
done

[[ "$(uname -s)" == Linux ]] || fail "chaos only supports Linux"

for tool in curl sha256sum tar; do
  command -v "$tool" >/dev/null 2>&1 || fail "required command not found: $tool"
done

case "$(uname -m)" in
  x86_64|amd64) ARCH=amd64; TARBALL_ARCH=amd64 ;;
  aarch64|arm64) ARCH=arm64; TARBALL_ARCH=arm64 ;;
  *) fail "unsupported architecture: $(uname -m) (supported: x86_64, aarch64)" ;;
esac

if [[ -z "$VERSION" ]]; then
  log "Resolving latest release..."
  RELEASE_URL="https://github.com/${REPO}/releases/latest"
  EFFECTIVE_URL="$(curl -fsSLI --retry 3 -A "$USER_AGENT" -o /dev/null -w '%{url_effective}' "$RELEASE_URL" || true)"
  if [[ "$EFFECTIVE_URL" =~ /tag/v([0-9]+\.[0-9]+\.[0-9]+([.-][A-Za-z0-9.-]+)?)$ ]]; then
    VERSION="${BASH_REMATCH[1]}"
  else
    fail "could not determine the latest release; retry later or pass --version VERSION"
  fi
fi

[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+([.-][A-Za-z0-9.-]+)?$ ]] || fail "invalid version: $VERSION"

if [[ -f /etc/debian_version ]] && command -v apt-get >/dev/null 2>&1; then
  PACKAGE="chaos_${VERSION}_${ARCH}.deb"
  INSTALL_MODE=deb
else
  PACKAGE="chaos_${VERSION}_linux_${TARBALL_ARCH}.tar.gz"
  INSTALL_MODE=tar
fi

if [[ "$DRY_RUN" -eq 1 ]]; then
  log "Would install $PACKAGE from ${BASE_URL}/v${VERSION}/$PACKAGE ($INSTALL_MODE)"
  exit 0
fi

if [[ "$(id -u)" -ne 0 ]]; then
  fail "run as root, e.g. curl -fsSL https://raw.githubusercontent.com/${REPO}/main/install.sh | sudo bash"
fi

if [[ "$INSTALL_MODE" == deb ]] && command -v dpkg-query >/dev/null 2>&1; then
  INSTALLED_VERSION="$(dpkg-query -W -f='${Version}' chaos 2>/dev/null || true)"
  if [[ "$INSTALLED_VERSION" == "$VERSION" && "$FORCE" -ne 1 ]]; then
    log "chaos $VERSION is already installed; use --force to reinstall"
    exit 0
  fi
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT
ASSET_URL="${BASE_URL}/v${VERSION}/${PACKAGE}"
CHECKSUMS_URL="${BASE_URL}/v${VERSION}/SHA256SUMS"

log "Downloading $PACKAGE..."
curl -fSL --retry 3 -A "$USER_AGENT" "$ASSET_URL" -o "$TMP_DIR/$PACKAGE"
curl -fSL --retry 3 -A "$USER_AGENT" "$CHECKSUMS_URL" -o "$TMP_DIR/SHA256SUMS"

EXPECTED="$(awk -v name="$PACKAGE" '$2 == name || $2 == "*" name { print $1; exit }' "$TMP_DIR/SHA256SUMS")"
[[ "$EXPECTED" =~ ^[[:xdigit:]]{64}$ ]] || fail "no valid checksum found for $PACKAGE"
printf '%s  %s\n' "$EXPECTED" "$TMP_DIR/$PACKAGE" | sha256sum -c -

if [[ "$INSTALL_MODE" == deb ]]; then
  command -v dpkg >/dev/null 2>&1 || fail "dpkg is required to install .deb packages"
  command -v apt-get >/dev/null 2>&1 || fail "apt-get is required to install .deb packages"
  log "Installing with apt (dependencies are resolved automatically)..."
  if ! DEBIAN_FRONTEND=noninteractive apt-get install -y -o Dpkg::Options::=--force-confold "$TMP_DIR/$PACKAGE"; then
    log "Refreshing apt package lists and retrying..."
    apt-get update
    DEBIAN_FRONTEND=noninteractive apt-get install -y -o Dpkg::Options::=--force-confold "$TMP_DIR/$PACKAGE"
  fi
else
  GLIBC_VERSION="$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}' || true)"
  [[ -n "$GLIBC_VERSION" ]] || fail "chaos requires glibc >= 2.36; musl-based systems such as Alpine are not supported"
  if [[ "$(printf '%s\n' 2.36 "$GLIBC_VERSION" | sort -V | head -n1)" != "2.36" ]]; then
    fail "chaos requires glibc >= 2.36; detected $GLIBC_VERSION (Debian 12+ / Ubuntu 24.04+ recommended)"
  fi
  log "Installing FHS package to /..."
  mkdir -p "$TMP_DIR/root"
  tar -xzf "$TMP_DIR/$PACKAGE" -C "$TMP_DIR/root"
  if [[ -e /etc/chaos/chaos.env ]]; then
    rm -f "$TMP_DIR/root/etc/chaos/chaos.env"
  fi
  cp -a "$TMP_DIR/root/." /
fi

if command -v systemctl >/dev/null 2>&1 && { [[ -d /run/systemd/system ]] || [[ "$(cat /proc/1/comm 2>/dev/null || true)" == systemd ]]; }; then
  log "Enabling and starting chaos.service..."
  systemctl daemon-reload
  systemctl enable --now chaos.service
else
  echo "Warning: systemd is not running; start chaos manually:" >&2
  echo "  set -a; . /etc/chaos/chaos.env; set +a" >&2
  echo "  /usr/lib/chaos/bin/chaos-api" >&2
fi

log "chaos $VERSION installed successfully"
echo "Dashboard: http://127.0.0.1:2030"
echo "Logs:      sudo journalctl -u chaos -f"

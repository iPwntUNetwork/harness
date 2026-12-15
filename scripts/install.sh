#!/usr/bin/env bash
# Install the harness binary.
#
# Usage:
#   scripts/install.sh [--bindir DIR] [--from-tarball FILE] [--binary FILE]
#
# Modes:
#   1. From a local tarball:   scripts/install.sh --from-tarball dist/harness-v0.1.0-x86_64-unknown-linux-gnu.tar.gz
#   2. From a local binary:    scripts/install.sh --binary target/release/harness
#   3. Download a release:     HARNESS_RELEASE=v0.1.0 scripts/install.sh
#      (downloads harness-v0.1.0-x86_64-unknown-linux-gnu.tar.gz + .sha256 from
#       GitHub Releases via curl, verifies the checksum, then installs)
#
# Default install dir: ~/.local/bin (override with --bindir or HARNESS_BINDIR).
# The script never overwrites `~/.harness` (runtime state is created by
# `harness init`).
set -euo pipefail

REPO="${HARNESS_REPO:-iPwntUNetwork/harness}"
VERSION="${HARNESS_RELEASE:-}"
BINDIR="${HARNESS_BINDIR:-$HOME/.local/bin}"
FROM_TARBALL=""
BINARY=""
ARCH="$(uname -m)"
TARGET="${ARCH}-unknown-linux-gnu"

while [ $# -gt 0 ]; do
  case "$1" in
    --bindir) BINDIR="$2"; shift 2 ;;
    --from-tarball) FROM_TARBALL="$2"; shift 2 ;;
    --binary) BINARY="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    -h|--help)
      sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'
      exit 0 ;;
    *) echo "install: unknown argument '$1'" >&2; exit 2 ;;
  esac
done

if [ "$(uname -s)" != "Linux" ]; then
  echo "install: this binary targets Linux (found $(uname -s))" >&2
  exit 1
fi
if [ ! -f /etc/os-release ] || ! grep -qi 'debian\|ubuntu' /etc/os-release; then
  echo "install: warning: this build targets Debian 12/13 (glibc >= 2.34); continuing on $(uname -s) $(uname -r)" >&2
fi
command -v curl >/dev/null 2>&1 || { echo "install: curl is required (model requests use it)" >&2; exit 1; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/harness-install.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

if [ -n "$FROM_TARBALL" ]; then
  TARBALL="$FROM_TARBALL"
  SHAFILE="${FROM_TARBALL}.sha256"
  if [ -f "$SHAFILE" ]; then
    ( cd "$(dirname "$TARBALL")" && sha256sum -c "$(basename "$SHAFILE")" ) || {
      echo "install: checksum verification failed" >&2; exit 1; }
  fi
  tar -xzf "$TARBALL" -C "$WORK"
  BINARY="$(find "$WORK" -type f -name harness | head -1)"
elif [ -z "$BINARY" ]; then
  if [ -z "$VERSION" ]; then
    # Resolve the latest release tag through the GitHub API (no auth needed
    # for public repos; curl is already a hard requirement).
    VERSION="$(curl -fsSL -m 30 "https://api.github.com/repos/${REPO}/releases/latest" \
      | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -1)"
    [ -n "$VERSION" ] || { echo "install: could not resolve latest release; pass --version or --from-tarball" >&2; exit 1; }
  fi
  NAME="harness-${VERSION}-${TARGET}"
  BASE="https://github.com/${REPO}/releases/download/${VERSION}"
  echo "==> downloading ${NAME}.tar.gz"
  curl -fsSL -m 120 -o "$WORK/${NAME}.tar.gz" "${BASE}/${NAME}.tar.gz"
  curl -fsSL -m 30 -o "$WORK/${NAME}.tar.gz.sha256" "${BASE}/${NAME}.tar.gz.sha256"
  ( cd "$WORK" && sha256sum -c "${NAME}.tar.gz.sha256" ) || {
    echo "install: checksum verification failed" >&2; exit 1; }
  tar -xzf "$WORK/${NAME}.tar.gz" -C "$WORK"
  BINARY="$(find "$WORK" -type f -name harness | head -1)"
fi

[ -n "$BINARY" ] && [ -f "$BINARY" ] || { echo "install: harness binary not found" >&2; exit 1; }

mkdir -p "$BINDIR"
install -m 0755 "$BINARY" "$BINDIR/harness"
echo "==> installed $BINDIR/harness"
"$BINDIR/harness" --version

case ":$PATH:" in
  *":$BINDIR:"*) ;;
  *) echo "note: $BINDIR is not on PATH; add: export PATH=\"$BINDIR:\$PATH\"" ;;
esac
echo "next: cd <project> && harness init && harness"

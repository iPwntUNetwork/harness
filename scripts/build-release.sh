#!/usr/bin/env bash
# Build the harness release binary and a tarball artifact.
#
# Usage:
#   scripts/build-release.sh [--out DIR] [--target TRIPLE] [--skip-tests]
#
# Output (default dist/):
#   harness-v<version>-<target>.tar.gz   (binary + LICENSE + README)
#   harness-v<version>-<target>.tar.gz.sha256
#
# Requirements: cargo (rustup or distro), tar, gzip, sha256sum. The build is
# intentionally dependency-free (no external crates), so `cargo build --release
# --offline` works on a machine with no crates.io access.
#
# Debian compatibility: the binary links only libc + libgcc_s. Built on
# Debian 12 (glibc 2.36) it requires at most GLIBC_2.34 symbols, so it runs
# unchanged on Debian 12 and Debian 13 (glibc 2.41). Verify with:
#   objdump -T target/release/harness | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

OUT="dist"
TARGET=""
SKIP_TESTS=0
while [ $# -gt 0 ]; do
  case "$1" in
    --out) OUT="$2"; shift 2 ;;
    --target) TARGET="$2"; shift 2 ;;
    --skip-tests) SKIP_TESTS=1; shift ;;
    -h|--help)
      sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
      exit 0 ;;
    *) echo "build-release: unknown argument '$1'" >&2; exit 2 ;;
  esac
done

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
if [ -z "$VERSION" ]; then
  echo "build-release: could not read version from Cargo.toml" >&2
  exit 1
fi

if [ -z "$TARGET" ]; then
  ARCH="$(uname -m)"
  TARGET="${ARCH}-unknown-linux-gnu"
fi

echo "==> harness v${VERSION} (${TARGET})"

if [ "$SKIP_TESTS" -eq 0 ]; then
  echo "==> running tests"
  cargo test --offline --quiet
fi

echo "==> cargo build --release"
if [ -z "${CARGO_TARGET_DIR:-}" ]; then
  cargo build --release --offline --quiet
  BIN="$ROOT/target/release/harness"
else
  cargo build --release --offline --quiet
  BIN="${CARGO_TARGET_DIR}/release/harness"
fi
if [ ! -x "$BIN" ]; then
  echo "build-release: binary not found at $BIN" >&2
  exit 1
fi

mkdir -p "$OUT"
STAGE="$(mktemp -d "${TMPDIR:-/tmp}/harness-stage.XXXXXX")"
trap 'rm -rf "$STAGE"' EXIT
NAME="harness-v${VERSION}-${TARGET}"
mkdir -p "$STAGE/$NAME"
cp "$BIN" "$STAGE/$NAME/harness"
cp README.md "$STAGE/$NAME/README.md"
[ -f LICENSE ] && cp LICENSE "$STAGE/$NAME/LICENSE"
cat > "$STAGE/$NAME/INSTALL.txt" <<EOF
harness v${VERSION} (${TARGET})

Install:
  install -m 0755 harness ~/.local/bin/harness
  # or: sudo install -m 0755 harness /usr/local/bin/harness

Then from any project directory:
  harness init      # create ~/.harness (config.toml, .env, profiles, sessions)
  harness           # open the interactive session (TTY) — type /help
  harness --version

Requires: Linux x86_64, glibc >= 2.34 (Debian 12: 2.36, Debian 13: 2.41),
and curl (model requests go through the system curl; python3 is optional for
MCP stdio servers).
EOF

TARBALL="$OUT/${NAME}.tar.gz"
tar -C "$STAGE" -czf "$TARBALL" "$NAME"
( cd "$OUT" && sha256sum "${NAME}.tar.gz" > "${NAME}.tar.gz.sha256" )

echo "==> artifact: $TARBALL ($(du -h "$TARBALL" | cut -f1))"
echo "==> sha256:   $(cat "$OUT/${NAME}.tar.gz.sha256")"
echo "==> glibc symbols required:"
if command -v objdump >/dev/null 2>&1; then
  objdump -T "$BIN" | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -3 | sed 's/^/    /'
else
  echo "    (objdump not available)"
fi

#!/usr/bin/env bash
# Build harness from source and install it to ~/.local/bin.
#
# Usage:
#   scripts/install-from-source.sh [--version TAG] [--branch NAME] [--bindir DIR]
#                                  [--repo URL] [--src-dir DIR]
#                                  [--skip-deps] [--keep-src]
#
# What it does:
#   1. Checks prerequisite tools (git, curl, python3, a C compiler) and installs
#      them with apt-get when missing (skip with --skip-deps).
#   2. Checks for a Rust toolchain >= 1.63; if cargo is missing it installs
#      rustup (https://sh.rustup.rs) and adds ~/.cargo/bin to PATH.
#   3. Clones https://github.com/iPwntUNetwork/harness.git into a temporary
#      directory, checks out the requested release tag (default: the latest
#      GitHub release, falling back to main), and runs `cargo build --release`.
#      The crate has no external dependencies, so no crates.io access needed.
#   4. Installs target/release/harness into ~/.local/bin (override --bindir or
#      HARNESS_BINDIR) and prints PATH guidance.
#
# Options:
#   --version TAG     Git tag to build (default: latest GitHub release)
#   --branch NAME     Git branch to build (alternative to --version)
#   --bindir DIR      Install directory (default: ~/.local/bin)
#   --repo URL        Git clone URL (default: https://github.com/iPwntUNetwork/harness.git)
#   --src-dir DIR     Build in this directory (default: a temp dir, removed after)
#   --skip-deps       Do not install missing prerequisites with apt-get
#   --keep-src        Keep the temporary clone after installing
#   -h, --help        Show this help
#
# The script never touches ~/.harness; run `harness init` afterwards.
# Environment: HARNESS_VERSION, HARNESS_BRANCH, HARNESS_BINDIR, HARNESS_REPO.
set -euo pipefail

REPO_URL="${HARNESS_REPO:-https://github.com/iPwntUNetwork/harness.git}"
VERSION="${HARNESS_VERSION:-}"
BRANCH="${HARNESS_BRANCH:-}"
BINDIR="${HARNESS_BINDIR:-$HOME/.local/bin}"
SRC_DIR=""
SKIP_DEPS=0
KEEP_SRC=0
MSRV="1.63"

while [ $# -gt 0 ]; do
  case "$1" in
    --version) VERSION="$2"; shift 2 ;;
    --branch) BRANCH="$2"; shift 2 ;;
    --bindir) BINDIR="$2"; shift 2 ;;
    --repo) REPO_URL="$2"; shift 2 ;;
    --src-dir) SRC_DIR="$2"; shift 2 ;;
    --skip-deps) SKIP_DEPS=1; shift ;;
    --keep-src) KEEP_SRC=1; shift ;;
    -h|--help)
      sed -n '2,32p' "$0" | sed 's/^# \{0,1\}//'
      exit 0 ;;
    *) echo "install-from-source: unknown argument '$1'" >&2; exit 2 ;;
  esac
done

if [ -n "$VERSION" ] && [ -n "$BRANCH" ]; then
  echo "install-from-source: pass either --version or --branch, not both" >&2
  exit 2
fi

log() { printf '==> %s\n' "$*"; }
warn() { printf 'install-from-source: warning: %s\n' "$*" >&2; }
die() { printf 'install-from-source: %s\n' "$*" >&2; exit 1; }

# --- prerequisites ----------------------------------------------------------

APT_PACKAGES=()
command -v git >/dev/null 2>&1 || APT_PACKAGES+=(git)
command -v curl >/dev/null 2>&1 || APT_PACKAGES+=(curl)
command -v python3 >/dev/null 2>&1 || APT_PACKAGES+=(python3)
command -v cc >/dev/null 2>&1 || command -v gcc >/dev/null 2>&1 || APT_PACKAGES+=(build-essential)

if [ "${#APT_PACKAGES[@]}" -gt 0 ]; then
  if [ "$SKIP_DEPS" -eq 1 ]; then
    die "missing prerequisites: ${APT_PACKAGES[*]} (re-run without --skip-deps to install via apt)"
  fi
  command -v apt-get >/dev/null 2>&1 || die "missing prerequisites (${APT_PACKAGES[*]}) and apt-get is not available; install them with your package manager"
  SUDO=""
  if [ "$(id -u)" -ne 0 ]; then
    command -v sudo >/dev/null 2>&1 || die "missing prerequisites (${APT_PACKAGES[*]}); install them as root or install sudo"
    SUDO="sudo"
  fi
  log "installing prerequisites: ${APT_PACKAGES[*]}"
  $SUDO apt-get update -qq
  $SUDO apt-get install -y ${APT_PACKAGES[*]}
fi

command -v git >/dev/null 2>&1 || die "git is required"
command -v curl >/dev/null 2>&1 || die "curl is required (model requests go through the system curl)"

# --- Rust toolchain ---------------------------------------------------------

if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi

if ! command -v cargo >/dev/null 2>&1; then
  log "cargo not found; installing Rust via rustup"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
  # shellcheck disable=SC1091
  [ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
  export PATH="$HOME/.cargo/bin:$PATH"
  command -v cargo >/dev/null 2>&1 || die "rustup finished but cargo is still not on PATH"
fi

RUSTC_VERSION="$(rustc --version | sed -n 's/^rustc \([0-9][0-9.]*\).*/\1/p')"
if [ -n "$RUSTC_VERSION" ]; then
  lower="$(printf '%s\n%s\n' "$MSRV" "$RUSTC_VERSION" | sort -V | head -1)"
  if [ "$lower" != "$MSRV" ]; then
    die "rustc $RUSTC_VERSION is too old (need >= $MSRV); run: rustup update"
  fi
fi
log "using $(rustc --version), $(cargo --version)"

# --- resolve the ref to build ----------------------------------------------

if [ -z "$VERSION" ] && [ -z "$BRANCH" ]; then
  SLUG="$(printf '%s' "$REPO_URL" | sed -E 's#^https?://github\.com/##; s#\.git$##')"
  VERSION="$(curl -fsSL -m 30 "https://api.github.com/repos/${SLUG}/releases/latest" 2>/dev/null \
    | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -1 || true)"
  if [ -n "$VERSION" ]; then
    log "latest release is $VERSION"
  else
    warn "could not resolve the latest release tag; building main"
    BRANCH="main"
  fi
fi
REF="${VERSION:-$BRANCH}"

# --- clone ----------------------------------------------------------------

CLEANUP=0
if [ -n "$SRC_DIR" ]; then
  mkdir -p "$SRC_DIR"
else
  SRC_DIR="$(mktemp -d "${TMPDIR:-/tmp}/harness-build.XXXXXX")"
  CLEANUP=1
fi
if [ "$KEEP_SRC" -eq 1 ]; then CLEANUP=0; fi
cleanup() { if [ "$CLEANUP" -eq 1 ]; then rm -rf "$SRC_DIR"; fi; }
trap cleanup EXIT

if [ -d "$SRC_DIR/.git" ]; then
  log "updating existing clone in $SRC_DIR"
  git -C "$SRC_DIR" fetch --tags --depth 1 origin "$REF" || git -C "$SRC_DIR" fetch --tags origin
  git -C "$SRC_DIR" -c advice.detachedHead=false checkout -q "$REF"
else
  log "cloning $REPO_URL ($REF)"
  git clone --depth 1 --branch "$REF" "$REPO_URL" "$SRC_DIR"
fi

# --- build and install ------------------------------------------------------

log "building release binary (no external crates)"
( cd "$SRC_DIR" && cargo build --release --quiet )

BIN="$SRC_DIR/target/release/harness"
[ -x "$BIN" ] || die "build finished but $BIN is missing"

mkdir -p "$BINDIR"
install -m 0755 "$BIN" "$BINDIR/harness"
log "installed $BINDIR/harness"
"$BINDIR/harness" --version

if [ "$CLEANUP" -eq 1 ]; then
  log "source directory $SRC_DIR will be removed (use --keep-src or --src-dir to keep it)"
elif [ -n "$SRC_DIR" ]; then
  log "source kept at $SRC_DIR"
fi

case ":$PATH:" in
  *":$BINDIR:"*) ;;
  *) echo "note: $BINDIR is not on PATH; add: export PATH=\"$BINDIR:\$PATH\"" ;;
esac
echo "next: cd <project> && harness init && harness"

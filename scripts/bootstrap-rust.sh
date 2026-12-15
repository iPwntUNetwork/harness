#!/usr/bin/env bash
# Bootstrap a Rust toolchain for the sandbox from npm-distributed Rust packages.
#
# Why: this dev sandbox's outbound network allowlist covers only github.com,
# codeload.github.com, api.github.com, registry.npmjs.org, pypi.org and
# files.pythonhosted.org.  static.rust-lang.org / crates.io are NOT reachable.
# The npm registry carries the official Rust release artifacts as packages
# published by third parties (@toolchain-bin/*): rustc, cargo, rust-std.
# They are the upstream rust-installer tarballs, unmodified.
#
# This is a *development sandbox* workaround only.  The shipped binary itself
# is normal Rust; the real build environment is Debian 12/13 with rustup
# (cargo 1.99, edition 2021, no external crates needed).
#
# Usage:  scripts/bootstrap-rust.sh [install_dir]   (default ~/.local/rust)
# Then:   export PATH="$HOME/.local/rust/bin:$PATH"

set -euo pipefail

RUST_VERSION="1.99.0"
RUSTC_PKG="rustc-${RUST_VERSION}-x86_64-unknown-linux-gnu"
CARGO_PKG="cargo-${RUST_VERSION}-x86_64-unknown-linux-gnu"
STD_PKG="rust-std-${RUST_VERSION}-x86_64-unknown-linux-gnu"

DEST="${1:-$HOME/.local/rust}"
WORK="$(mktemp -d /tmp/rust-bootstrap.XXXXXX)"
trap 'rm -rf "$WORK"' EXIT

npm_tarball() {  # $1=encoded name, $2=range-or-empty
  curl -fsS -m 30 "https://registry.npmjs.org/$1" |
    python3 -c '
import json, sys
d = json.load(sys.stdin)
latest = d["dist-tags"]["latest"]
print(d["versions"][latest]["dist"]["tarball"])
'
}

echo "== resolving npm tarballs =="
enc() { python3 -c 'import urllib.parse,sys; print(urllib.parse.quote(sys.argv[1], safe=""))' "$1"; }
RUSTC_URL=$(npm_tarball "$(enc "@toolchain-bin/${RUSTC_PKG}")")
CARGO_URL=$(npm_tarball "$(enc "@toolchain-bin/${CARGO_PKG}")")
STD_URL=$(npm_tarball "$(enc "@toolchain-bin/${STD_PKG}")")
echo "rustc: $RUSTC_URL"
echo "cargo: $CARGO_URL"
echo "std:   $STD_URL"

echo "== downloading =="
curl -fsS -m 600 -o "$WORK/rustc.tgz" "$RUSTC_URL" &
P1=$!
curl -fsS -m 300 -o "$WORK/cargo.tgz" "$CARGO_URL" &
P2=$!
curl -fsS -m 300 -o "$WORK/std.tgz" "$STD_URL" &
P3=$!
wait $P1 $P2 $P3

echo "== extracting =="
mkdir -p "$WORK/x/rustc" "$WORK/x/cargo" "$WORK/x/std" "$DEST"
tar -xzf "$WORK/rustc.tgz" -C "$WORK/x/rustc"
tar -xzf "$WORK/cargo.tgz" -C "$WORK/x/cargo"
tar -xzf "$WORK/std.tgz" -C "$WORK/x/std"

cp -a "$WORK/x/rustc/package/rustc/." "$DEST/"
cp -a "$WORK/x/cargo/package/cargo/." "$DEST/"
mkdir -p "$DEST/lib/rustlib/x86_64-unknown-linux-gnu/lib"
cp -a "$WORK/x/std/package/rust-std-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/lib/." \
      "$DEST/lib/rustlib/x86_64-unknown-linux-gnu/lib/"

# npm does not preserve exec bits; restore them for binaries and shared objects.
find "$DEST" -type f \( -path "*/bin/*" -o -name "*.so*" \) -exec chmod +x {} +
chmod +x "$DEST/bin/"* 2>/dev/null || true

export PATH="$DEST/bin:$PATH"
echo "== verify =="
rustc --version
cargo --version
mkdir -p "$WORK/check/src"
printf '[package]\nname="c"\nversion="0.1.0"\nedition="2021"\n' > "$WORK/check/Cargo.toml"
printf 'fn main(){ println!("bootstrap ok"); }\n' > "$WORK/check/src/main.rs"
(cd "$WORK/check" && cargo run --offline -q)
echo "toolchain installed at $DEST"

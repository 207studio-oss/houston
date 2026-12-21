#!/bin/sh
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
cargo_home=${CARGO_HOME:-$HOME/.cargo}
rustup_home=${RUSTUP_HOME:-$HOME/.rustup}
sep=$(printf '\037')
flags="--remap-path-prefix=$HOME=/user"
flags="$flags$sep--remap-path-prefix=$rustup_home=/rustup"
flags="$flags$sep--remap-path-prefix=$cargo_home=/cargo"
flags="$flags$sep--remap-path-prefix=$here=/houston"
cd "$here"
RUSTC_WRAPPER= CARGO_ENCODED_RUSTFLAGS=$flags cargo build --release --locked -p hstn
target=$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
binary=$target/release/hstn
sh "$here/release/leak-check.sh" "$binary"
echo "release: hstn $(shasum -a 256 "$binary" | cut -d ' ' -f 1)"

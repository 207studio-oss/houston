#!/bin/sh
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
prefix=${HSTN_INSTALL_DIR:-$HOME/.local/bin}
toolchain=${HSTN_NIGHTLY_TOOLCHAIN:-nightly}

if ! command -v rustup >/dev/null 2>&1; then
  echo "hstn install: rustup is required to build compiler/hstn-rustc" >&2
  exit 1
fi

nightly_rustc=$(rustup which --toolchain "$toolchain" rustc)
nightly_cargo=$(dirname "$nightly_rustc")/cargo
driver_target=${HSTN_DRIVER_TARGET_DIR:-$here/target/hstn-driver}

mkdir -p "$prefix"

cd "$here"
RUSTC_WRAPPER= CARGO_BUILD_RUSTC_WRAPPER= RUSTC_WORKSPACE_WRAPPER= CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER= \
  HSTN=off cargo build --release --locked -p hstn
workspace_target=$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')

RUSTC_WRAPPER= CARGO_BUILD_RUSTC_WRAPPER= RUSTC_WORKSPACE_WRAPPER= CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER= \
  RUSTC="$nightly_rustc" CARGO_BUILD_RUSTC="$nightly_rustc" \
  "$nightly_cargo" build --release --locked --bins \
  --manifest-path "$here/compiler/hstn-rustc/Cargo.toml" \
  --target-dir "$driver_target"

if [ "$(uname -s)" = Darwin ]; then
  sh "$here/scripts/check-macos-bundle.sh" "$driver_target/release" "$("$nightly_rustc" --print sysroot)"
fi

cp "$workspace_target/release/hstn" "$prefix/hstn"
cp "$driver_target/release/hstn-rustc" "$prefix/hstn-rustc"
cp "$driver_target/release/hstn-rustc-driver" "$prefix/hstn-rustc-driver"
chmod +x "$prefix/hstn" "$prefix/hstn-rustc" "$prefix/hstn-rustc-driver"

echo "Installed Houston (hstn) binaries to $prefix:"
echo "  $prefix/hstn"
echo "  $prefix/hstn-rustc"
echo "  $prefix/hstn-rustc-driver"
echo "Run '$prefix/hstn doctor' to verify your environment."

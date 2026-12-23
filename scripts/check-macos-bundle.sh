#!/bin/sh
set -eu
stage=$1
sysroot=$2
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
unset HSTN_SYSROOT DYLD_LIBRARY_PATH DYLD_FALLBACK_LIBRARY_PATH HSTN_RUSTC_DRIVER
export HSTN_HOME="$scratch/cache"
for bin in hstn-rustc hstn-rustc-driver; do
  commands=$(otool -l "$stage/$bin")
  if printf '%s\n' "$commands" | grep -F 'cmd LC_RPATH' >/dev/null; then
    echo "unexpected LC_RPATH in $bin" >&2
    exit 1
  fi
done
export RUSTUP_HOME="$scratch/rustup"
mkdir -p "$RUSTUP_HOME/toolchains"
local_root="$RUSTUP_HOME/toolchains/${sysroot##*/}"
ln -s "$sysroot" "$local_root"
actual=$("$stage/hstn-rustc" --print sysroot)
test "$actual" = "$local_root"
"$stage/hstn-rustc" -vV
if HSTN_SYSROOT="$scratch" "$stage/hstn-rustc" --version 2>"$scratch/error"; then
  exit 1
fi
grep -q 'matching nightly' "$scratch/error"

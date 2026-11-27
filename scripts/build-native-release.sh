#!/usr/bin/env bash
# Release build of the engine library (native/warren_sdk_frb) and of the
# daemon (native/warrend), the way they have to be built to load on macOS.
#
#   bash scripts/build-native-release.sh [frb] [warrend]
#
# Both crates when none is named. CARGO_TARGET_DIR is honoured.
#
# A bare `cargo build --release` on a Mac leaves rustc's rust-objcopy strip in
# charge, which can emit a string table that the dyld of macOS 27 refuses to
# dlopen (native/macos-release-strip.toml has the detail). This script hands
# the strip to Apple's linker, then refuses any Mach-O dyld would not load.
# The config is scoped to Apple targets, so on Linux this is a plain release
# build.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
STRIP_CONFIG="$ROOT/native/macos-release-strip.toml"

BUILD_FRB=0
BUILD_WARREND=0
for arg in "$@"; do
  case "$arg" in
    frb) BUILD_FRB=1 ;;
    warrend) BUILD_WARREND=1 ;;
    *)
      echo "usage: bash scripts/build-native-release.sh [frb] [warrend]" >&2
      exit 2
      ;;
  esac
done
if [ "$BUILD_FRB" = 0 ] && [ "$BUILD_WARREND" = 0 ]; then
  BUILD_FRB=1
  BUILD_WARREND=1
fi

output_dir() {
  echo "${CARGO_TARGET_DIR:-$ROOT/native/$1/target}/release"
}

if [ "$BUILD_FRB" = 1 ]; then
  (cd "$ROOT/native/warren_sdk_frb" && cargo build --release --config "$STRIP_CONFIG")
fi
if [ "$BUILD_WARREND" = 1 ]; then
  (cd "$ROOT/native/warrend" && cargo build --release --config "$STRIP_CONFIG")
fi

if [ "$(uname -s)" = Darwin ]; then
  if [ "$BUILD_FRB" = 1 ]; then
    python3 -I "$ROOT/scripts/check-macho-loadable.py" "$(output_dir warren_sdk_frb)/libwarren_sdk_frb.dylib"
  fi
  if [ "$BUILD_WARREND" = 1 ]; then
    python3 -I "$ROOT/scripts/check-macho-loadable.py" "$(output_dir warrend)/warrend"
  fi
fi

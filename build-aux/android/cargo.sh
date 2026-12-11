#!/bin/sh
# Called by Meson: build libtributary.so against the C libraries in its build tree.
#   cargo.sh <meson build dir> <cpu> <output>
set -eu
app=$(dirname "$0")/app
target=$2-linux-android
clang=$ANDROID_NDK/toolchains/llvm/prebuilt/linux-x86_64/bin
upper=$(echo "$target" | tr 'a-z-' 'A-Z_')
lower=$(echo "$target" | tr - _)
export PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_LIBDIR="$1/meson-uninstalled" PKG_CONFIG_PATH=
# 31 is Pixiewood's minSdk.
export "CARGO_TARGET_${upper}_LINKER=$clang/${target}31-clang"
export "CC_$lower=$clang/${target}31-clang" "CXX_$lower=$clang/${target}31-clang++" "AR_$lower=$clang/llvm-ar"
cargo build --locked --release --lib --target "$target" --manifest-path "$app/Cargo.toml"
cp "$app/target/$target/release/libtributary.so" "$3"

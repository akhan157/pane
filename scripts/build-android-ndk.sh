#!/usr/bin/env bash
# Builds the Rust client library into the Android project.
#   build-android-ndk.sh [arm64-v8a|x86_64]...   (default: arm64-v8a; x86_64 is for emulators)
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
API=30
SDK=${ANDROID_HOME:-$HOME/Android/Sdk}
NDK=${ANDROID_NDK_HOME:-$(ls -d "$SDK"/ndk/* | sort -V | tail -1)}
# Lets the build script of libopus find the toolchain.
export ANDROID_NDK_HOME=$NDK ANDROID_PLATFORM=android-$API ANDROID_STL=none
BIN=$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin
# Messages about errors contain paths of source files. They need not say who built it.
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=/build"
export CFLAGS="${CFLAGS:-} -ffile-prefix-map=$HOME=/build"

for abi in "${@:-arm64-v8a}"; do
    case $abi in
        arm64-v8a) target=aarch64-linux-android ;;
        x86_64) target=x86_64-linux-android ;;
        *) echo "unknown ABI $abi" >&2; exit 1 ;;
    esac
    rustup target list --installed | grep -qx $target || rustup target add $target
    env=${target//-/_}
    export "CC_$env=$BIN/$target$API-clang" "AR_$env=$BIN/llvm-ar" \
        "CARGO_TARGET_${env^^}_LINKER=$BIN/$target$API-clang"
    (cd "$ROOT" && cargo build --release -p pane-android-core --target $target)
    out=$ROOT/android/app/src/main/jniLibs/$abi/libpane_android_core.so
    mkdir -p "$(dirname "$out")"
    "$BIN/llvm-strip" --strip-unneeded -o "$out" "$ROOT/target/$target/release/libpane_android_core.so"

    # Newer phones use 16 KiB pages and refuse libraries aligned to less.
    "$BIN/llvm-readelf" -lW "$out" | awk '$1 == "LOAD" && strtonum($NF) < 16384 { bad = 1 } END { exit bad }' ||
        { echo "$abi: segments are not aligned to 16 KiB" >&2; exit 1; }
    "$BIN/llvm-nm" -D --defined-only "$out" | grep -q Java_io_github_akhan157_pane_Native_connect ||
        { echo "$abi: JNI functions are missing" >&2; exit 1; }
    echo "$out ($(stat -c%s "$out") bytes)"
done

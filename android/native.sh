#!/bin/sh
# Builds the Rust library for Android and writes the Kotlin code for it. Needs the NDK
# (ANDROID_NDK_HOME) and Rust with the targets below.
set -eu
cd "$(dirname "$0")/.."
tools=$(echo "$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*/bin)
out=android/kybisis/src/main

build() { # Rust's name, Android's name, the compiler's name
    variable=$(echo "$1" | tr a-z- A-Z_)
    # Newer devices have pages of 16 KiB.
    env "CC_$(echo "$1" | tr - _)=$tools/$3-clang" "AR_$(echo "$1" | tr - _)=$tools/llvm-ar" \
        "CARGO_TARGET_${variable}_LINKER=$tools/$3-clang" \
        "CARGO_TARGET_${variable}_RUSTFLAGS=-C link-arg=-Wl,-z,max-page-size=16384" \
        cargo build --release --locked -p kybisis-bindings --target "$1"
    mkdir -p "$out/jniLibs/$2"
    "$tools/llvm-strip" -o "$out/jniLibs/$2/libkybisis_bindings.so" "target/$1/release/libkybisis_bindings.so"
}
build aarch64-linux-android arm64-v8a aarch64-linux-android26
build armv7-linux-androideabi armeabi-v7a armv7a-linux-androideabi26
build x86_64-linux-android x86_64 x86_64-linux-android26
ls -l "$out"/jniLibs/*

# For this computer: the program that writes the code, and the library that the tests use.
cargo build --locked -p kybisis-bindings --features bindgen
library=$(ls target/debug/libkybisis_bindings.so target/debug/libkybisis_bindings.dylib 2> /dev/null | head -n 1)
target/debug/uniffi-bindgen generate --library "$library" --language kotlin --no-format --out-dir "$out/kotlin"

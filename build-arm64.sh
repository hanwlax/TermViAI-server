#!/bin/sh
# Cross-build a self-contained Linux AArch64 executable without a glibc sysroot.
set -eu
cd "$(dirname "$0")"
export CC_aarch64_unknown_linux_musl="${CC_aarch64_unknown_linux_musl:-clang}"
export AR_aarch64_unknown_linux_musl="${AR_aarch64_unknown_linux_musl:-ar}"
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
exec cargo build --release --locked --target aarch64-unknown-linux-musl "$@"

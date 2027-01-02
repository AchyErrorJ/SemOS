#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
SEMOS_BUILD="$ROOT/tools/semos-build/semos-build"
mkdir -p "$(dirname "$SEMOS_BUILD")"
rustc --edition=2021 -o "$SEMOS_BUILD" "$ROOT/tools/semos-build/src/main.rs"
GIT_HASH="$(git rev-parse --short HEAD)"
GIT_DIRTY="$(git status --porcelain | wc -l)"
if [ "$GIT_DIRTY" -ne 0 ]; then GIT_DIRTY="-dirty"; else GIT_DIRTY=""; fi
export SEMOS_BUILD_TAG="${SEMOS_BUILD_TAG:-host-${GIT_HASH}${GIT_DIRTY}}"
export SEMOS_BUILD_DATE="${SEMOS_BUILD_DATE:-$(date -u +%Y-%m-%dT%H:%M:%SZ)}"
export SEMOS_RUSTC_VERSION="${SEMOS_RUSTC_VERSION:-$(rustc --version)}"
export SEMOS_NETLOG_TARGET="${SEMOS_NETLOG_TARGET:-192.168.1.135:9000}"
echo "Kernel image build tag: ${SEMOS_BUILD_TAG}"
echo "Kernel image build date: ${SEMOS_BUILD_DATE}"
(cd user-programs/sem-sh && cargo build --release)
(cd user-programs/sem-git && cargo build --release)
WORK=/tmp/semos-kernel-image-host-plan
SYSROOT="$ROOT/user-programs/rustc-host/sysroot-test/target/x86_64-unknown-none/release/deps"
OUT=/tmp/semos-kernel-image-host

"$SEMOS_BUILD" make-kernel-image-plan
rm -rf "$WORK"
mkdir -p "$WORK/src"
tar -xf out/semos-kernel-image-source.tar -C "$WORK/src"
"$SEMOS_BUILD" raw run-plan out/kernel-image.plan \
  "$WORK/src" image /tmp/semos-host-kernel-image-plan.log

(cd tools/semos-kernel-link && cargo build --release)
ROOT_RLIB="$WORK/src/deps/libsemantic_os_x86_64-selfdev.rlib"
mapfile -t RLIBS < <(find "$WORK/src/deps" -maxdepth 1 -name '*.rlib' ! -name 'libsemantic_os_x86_64-selfdev.rlib' | sort)
RLIBS+=(
  "$SYSROOT/libcore-53344cc650ffcdf9.rlib"
  "$SYSROOT/libcompiler_builtins-fb74582bf62b1baa.rlib"
  "$SYSROOT/liballoc-custom.rlib"
)
RUNTIME_CANDIDATES=("$HOME/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-none/lib"/libcompiler_builtins-*.rlib)
RLIBS+=("${RUNTIME_CANDIDATES[0]}")
tools/semos-kernel-link/target/release/semos-kernel-link "$OUT" "$ROOT_RLIB" "${RLIBS[@]}"
"$SEMOS_BUILD" make-kernel-image-runtime \
  --deps="$WORK/src/deps" --output="$ROOT/out/semos-kernel-image-runtime.tar"
(cd x86_64-runner && cargo run --release -- "$OUT")
readelf -h "$OUT"
sha256sum "$OUT" "$OUT.img"
echo 'VERDICT: PASS'

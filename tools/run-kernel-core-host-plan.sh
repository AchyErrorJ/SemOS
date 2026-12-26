#!/usr/bin/env bash
# Validate every generated kernel-core invocation with rustc-host before
# running the much slower SemOS guest harness.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
SEMOS_BUILD="$ROOT/tools/semos-build/semos-build"
mkdir -p "$(dirname "$SEMOS_BUILD")"
rustc --edition=2021 -o "$SEMOS_BUILD" "$ROOT/tools/semos-build/src/main.rs"
"$SEMOS_BUILD" make-kernel-core-plan --skip-cargo
rm -rf /tmp/semos-kernel-host-plan
mkdir -p /tmp/semos-kernel-host-plan/src
tar -xf out/semos-kernel-core-source.tar -C /tmp/semos-kernel-host-plan/src
"$SEMOS_BUILD" raw run-plan out/kernel-core.plan \
  /tmp/semos-kernel-host-plan/src core /tmp/semos-host-kernel-plan.log

RLIB=/tmp/semos-kernel-host-plan/src/deps/libkernel_core-selfdev.rlib
SYSROOT="$ROOT/user-programs/rustc-host/sysroot-test/target/x86_64-unknown-none/release/deps"
test -f "$RLIB"
ar t "$RLIB"
sha256sum out/semos-kernel-core-source.tar "$RLIB"
RUSTC_BOOTSTRAP=1 user-programs/rustc-host/target/x86_64-unknown-linux-gnu/release/rustc-host \
  --crate-name kernel_core_smoke --crate-type lib --edition=2021 --emit=metadata \
  -o /tmp/kernel-core-smoke-host.rmeta \
  user-programs/semos-rustc/test-sources/kernel-core-smoke.rs \
  --extern "core=$SYSROOT/libcore-53344cc650ffcdf9.rmeta" \
  --extern "compiler_builtins=$SYSROOT/libcompiler_builtins-fb74582bf62b1baa.rmeta" \
  --extern "alloc=$SYSROOT/liballoc-custom.rmeta" \
  --extern "kernel_core=$RLIB" \
  -L "dependency=$SYSROOT" -L dependency=/tmp/semos-kernel-host-plan/src/deps \
  --target x86_64-unknown-none
ls -lh "$RLIB" /tmp/kernel-core-smoke-host.rmeta
echo 'VERDICT: PASS'

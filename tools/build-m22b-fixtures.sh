#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="$ROOT/out"
KERNEL="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64"
STUB="$ROOT/tools/chainstub/target/x86_64-unknown-uefi/release/semos-chainstub.efi"
SEMOS_BUILD="$ROOT/tools/semos-build/semos-build"
mkdir -p "$OUT"
rustc --edition=2021 -o "$SEMOS_BUILD" "$ROOT/tools/semos-build/src/main.rs"

cd "$ROOT/tools/chainstub"
cargo build --release

build_kernel() {
  local tag="$1" features="$2" output="$3"
  echo "===== building $tag ($features) ====="
  cd "$ROOT/kernel-x86_64"
  SEMOS_BUILD_TAG="$tag" cargo build --release --features "$features"
  cp "$KERNEL" "$output"
}

build_kernel REBUILD-A m22b-test "$OUT/m22b-kernel-a.elf"
cd "$ROOT/x86_64-runner"
cargo run --release
"$SEMOS_BUILD" make-m22b-image "$KERNEL.img" "$STUB" "$OUT/m22b-image-a.img"

build_kernel REBUILD-B m22b-test "$OUT/m22b-kernel-b.elf"
build_kernel REBUILD-SAB m22b-test,rebuild-sabotage "$OUT/m22b-kernel-sab.elf"

ls -lh "$OUT/m22b-image-a.img" "$OUT/m22b-kernel-a.elf" \
  "$OUT/m22b-kernel-b.elf" "$OUT/m22b-kernel-sab.elf"

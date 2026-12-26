#!/usr/bin/env bash
# Build the full kernel-core crate graph on SemOS, consume its metadata,
# export the rlib through SemOS Git, and verify that artifact with real Git
# and rustc-host. The guest is intentionally RAM-only: write-through SemFS
# journaling is not suitable for multi-minute compiler output appends.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SEMOS_BUILD="$ROOT/tools/semos-build/semos-build"
mkdir -p "$(dirname "$SEMOS_BUILD")"
rustc --edition=2021 -o "$SEMOS_BUILD" "$ROOT/tools/semos-build/src/main.rs" || exit 1
IMG="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img"
ELF="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64"
ARCHIVE="$ROOT/out/semos-kernel-core-source.tar"
PLAN="$ROOT/out/kernel-core.plan"
QEMUR="$HOME/qemu-root/usr"
QEMU="$QEMUR/bin/qemu-system-x86_64"
OVMF_CODE="$QEMUR/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS=/tmp/OVMF_VARS_KERNEL_CORE.fd
LOG=/tmp/kernel-core-boot.log
REPO=/tmp/semos-kernel-core-mirror.git
ONBOX_DIR=/tmp/semos-kernel-core-onbox
ONBOX_RLIB="$ONBOX_DIR/libkernel_core-selfdev.rlib"
CPU_ARGS=(-cpu max)
if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then CPU_ARGS=(-enable-kvm -cpu host); fi
START=$(date +%s)

cleanup() {
  [ -n "${QPID:-}" ] && kill "$QPID" 2>/dev/null || true
  [ -n "${CATPID:-}" ] && kill "$CATPID" 2>/dev/null || true
  [ -n "${HTTP_PID:-}" ] && kill "$HTTP_PID" 2>/dev/null || true
  [ -n "${SERVER:-}" ] && kill "$SERVER" 2>/dev/null || true
}
trap cleanup EXIT

if [ "${SKIP_PLAN:-0}" != 1 ]; then
  "$SEMOS_BUILD" make-kernel-core-plan --skip-cargo || exit 1
fi
HASH=$(sha256sum "$ARCHIVE" | cut -c1-16)
if [ "${SKIP_BUILD:-0}" != 1 ]; then
  (cd "$ROOT/user-programs/sem-sh" && cargo build --release) || exit 1
  (cd "$ROOT/user-programs/semos-rustc" && cargo build --release) || exit 1
  (cd "$ROOT/kernel-x86_64" && SEMOS_SOURCE_TEST_HASH="$HASH" cargo build --release --features kernel-core-test) || exit 1
  (cd "$ROOT/x86_64-runner" && cargo run --release) || exit 1
fi
for file in "$IMG" "$ROOT/out/sysroot.img" "$OVMF_CODE" "$ARCHIVE" "$PLAN"; do
  [ -f "$file" ] || { echo "missing $file"; exit 1; }
done
[ "$IMG" -nt "$ELF" ] || { echo "stale $IMG — run x86_64-runner after the kernel build"; exit 1; }

rm -rf "$REPO" "$ONBOX_DIR"
mkdir -p "$ONBOX_DIR"
rm -f "$LOG" /tmp/kernel-core-smoke-onbox.rmeta
"$SEMOS_BUILD" git-mirror-server --repo "$REPO" --bind 127.0.0.1 --port 9419 >/tmp/kernel-core-git-server.log 2>&1 &
SERVER=$!
"$SEMOS_BUILD" raw http-serve 8000 "$ROOT/out" "$(basename "$ARCHIVE")" >/tmp/kernel-core-http.log 2>&1 &
HTTP_PID=$!
sleep 1
cp "$QEMUR/share/OVMF/OVMF_VARS_4M.fd" "$OVMF_VARS"
rm -f /tmp/kcore.in /tmp/kcore.out
mkfifo /tmp/kcore.in /tmp/kcore.out
cat /tmp/kcore.out > "$LOG" &
CATPID=$!
setsid nohup "$QEMU" "${CPU_ARGS[@]}" -m 8192 \
  -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
  -drive if=pflash,format=raw,file="$OVMF_VARS" \
  -drive format=raw,file="$IMG" \
  -drive id=sysdisk,file="$ROOT/out/sysroot.img",if=none,format=raw \
  -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
  -netdev user,id=n0 -device e1000e,netdev=n0 \
  -object filter-dump,id=pcap,netdev=n0,file=/tmp/kernel-core-qemu.pcap \
  -d guest_errors -D /tmp/kernel-core-qemu-debug.log \
  -serial pipe:/tmp/kcore -display none -no-reboot \
  < /dev/null > /tmp/kernel-core-qemu.stderr 2>&1 &
QPID=$!

wait_for() {
  local pattern="$1" timeout="$2"
  for second in $(seq 1 "$timeout"); do
    grep -aEq "$pattern" "$LOG" 2>/dev/null && return 0
    if grep -aEq '(^|sem-sh\$ )KERNEL_CORE_(PLAN|METADATA|EXPORT_COPY|GIT)_FAIL|SOURCE_IMPORT_FAIL|BUILD_TIMEOUT|source HTTP request failed|KERNEL PANIC' "$LOG" 2>/dev/null; then
      return 1
    fi
    kill -0 "$QPID" 2>/dev/null || return 1
    if [ "$second" -gt 0 ] && [ "$(( second % 300 ))" -eq 0 ]; then
      echo "progress: $(grep -a '\[kernel-core-plan\]' "$LOG" | tail -1)"
    fi
    sleep 1
  done
  echo "missing $pattern in $LOG"
  return 1
}
fail() {
  echo "$1"
  tail -120 "$LOG"
  exit 1
}
host_export() {
  git --git-dir="$REPO" cat-file -e master:libkernel_core-selfdev.rlib || return 1
  git --git-dir="$REPO" archive master | tar -x -C "$ONBOX_DIR" || return 1
  git --git-dir="$REPO" fsck --no-dangling || return 1
  ar t "$ONBOX_RLIB" || return 1
  sha256sum "$ARCHIVE" "$ONBOX_RLIB"
}

wait_for 'sem-sh\$' 180 || fail 'shell did not start'
wait_for 'SHA-256 verified' 600 || fail 'source import failed'
wait_for '(^|sem-sh\$ )KERNEL_CORE_BUILD_PASS' 14400 || fail 'on-box kernel-core build failed'
wait_for '(^|sem-sh\$ )KERNEL_CORE_METADATA_PASS' 600 || fail 'on-box metadata consumer failed'
wait_for 'script complete' 600 || fail 'kernel-core test did not complete'
host_export || fail 'rlib export or Git verification failed'

SYSROOT="$ROOT/user-programs/rustc-host/sysroot-test/target/x86_64-unknown-none/release/deps"
RUSTC_BOOTSTRAP=1 "$ROOT/user-programs/rustc-host/target/x86_64-unknown-linux-gnu/release/rustc-host" \
  --crate-name kernel_core_smoke --crate-type lib --edition=2021 --emit=metadata \
  -o /tmp/kernel-core-smoke-onbox.rmeta \
  "$ROOT/user-programs/semos-rustc/test-sources/kernel-core-smoke.rs" \
  --extern "core=$SYSROOT/libcore-53344cc650ffcdf9.rmeta" \
  --extern "compiler_builtins=$SYSROOT/libcompiler_builtins-fb74582bf62b1baa.rmeta" \
  --extern "alloc=$SYSROOT/liballoc-custom.rmeta" \
  --extern "kernel_core=$ONBOX_RLIB" \
  -L "dependency=$SYSROOT" -L "dependency=$ONBOX_DIR" --target x86_64-unknown-none \
  || fail 'host could not consume the on-box kernel-core rlib'

grep -a 'kernel-core-test\|KERNEL_CORE_BUILD_PASS\|KERNEL_CORE_METADATA_PASS\|export kernel core rlib' "$LOG" | tail -40
echo "host consumer: /tmp/kernel-core-smoke-onbox.rmeta"
echo "elapsed: $(( $(date +%s) - START )) seconds"
echo 'VERDICT: PASS'

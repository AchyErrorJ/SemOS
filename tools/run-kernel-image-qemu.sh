#!/usr/bin/env bash
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SEMOS_BUILD="$ROOT/tools/semos-build/semos-build"
mkdir -p "$(dirname "$SEMOS_BUILD")"
rustc --edition=2021 -o "$SEMOS_BUILD" "$ROOT/tools/semos-build/src/main.rs" || exit 1

mkdir -p "$ROOT/out"
exec 9>"$ROOT/out/kernel-image-qemu.lock"
flock -n 9 || {
  echo "another kernel-image QEMU run is active ($(cat "$ROOT/out/kernel-image-qemu.lock.pid" 2>/dev/null))"
  exit 1
}
echo $$ >"$ROOT/out/kernel-image-qemu.lock.pid"
IMG="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img"
ELF="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64"
SOURCE="$ROOT/out/semos-kernel-image-source.tar"
RUNTIME="$ROOT/out/semos-kernel-image-runtime.tar"
CHECKPOINT="$ROOT/out/semos-kernel-image-checkpoint.tar"
PLAN="$ROOT/out/kernel-image.plan"
QEMUR="$HOME/qemu-root/usr"
QEMU="$QEMUR/bin/qemu-system-x86_64"
OVMF_CODE="$QEMUR/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS=/tmp/OVMF_VARS_KERNEL_IMAGE_BUILD.fd
LOG="$ROOT/out/kernel-image-build.log"
REPO="$ROOT/out/kernel-image-checkpoint.git"
ONBOX_DIR=/tmp/semos-kernel-image-onbox
ONBOX_ELF="$ONBOX_DIR/semantic-os-x86_64-onbox"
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

if [ "${SKIP_HOST_PLAN:-0}" != 1 ]; then
  bash "$ROOT/tools/run-kernel-image-host-plan.sh" || exit 1
fi
if [ "${FRESH:-0}" = 1 ]; then
  rm -rf "$REPO"
fi
RESUME_EXTRA=()
if [ "${REUSE_ROOT:-0}" = 1 ]; then RESUME_EXTRA+=(--reuse-root); fi
"$SEMOS_BUILD" make-kernel-image-resume \
  --plan "$PLAN" --mirror "$REPO" --generated /tmp/semos-kernel-image-host-plan/src/out \
  --output "$CHECKPOINT" "${RESUME_EXTRA[@]}" || exit 1
SOURCE_HASH=$(sha256sum "$SOURCE" | cut -c1-16)
RUNTIME_HASH=$(sha256sum "$RUNTIME" | cut -c1-16)
CHECKPOINT_HASH=$(sha256sum "$CHECKPOINT" | cut -c1-16)
if [ "${SKIP_BUILD:-0}" != 1 ]; then
  (cd "$ROOT/user-programs/semos-kernel-link" && cargo build --release) || exit 1
  KERNEL_LINK_ELF="$ROOT/user-programs/semos-kernel-link/target/x86_64-unknown-none/release/semos-kernel-link"
  [ "$(readelf -h "$KERNEL_LINK_ELF" | sed -n 's/  Type: *\([A-Z_]*\).*/\1/p')" = "EXEC" ] || {
    echo "semos-kernel-link must be ET_EXEC; the SemOS loader does not process PIE relocations"
    exit 1
  }
  (cd "$ROOT/user-programs/sem-sh" && cargo build --release) || exit 1
  (cd "$ROOT/user-programs/sem-git" && cargo build --release) || exit 1
  (cd "$ROOT/user-programs/semos-rustc" && cargo build --release) || exit 1
  (cd "$ROOT/kernel-x86_64" && SEMOS_SOURCE_TEST_HASH="$SOURCE_HASH" SEMOS_RUNTIME_TEST_HASH="$RUNTIME_HASH" SEMOS_CHECKPOINT_TEST_HASH="$CHECKPOINT_HASH" cargo build --release --features kernel-image-test) || exit 1
  (cd "$ROOT/x86_64-runner" && cargo run --release) || exit 1
fi
for file in "$IMG" "$ROOT/out/sysroot.img" "$OVMF_CODE" "$SOURCE" "$RUNTIME" "$CHECKPOINT" "$PLAN"; do
  [ -f "$file" ] || { echo "missing $file"; exit 1; }
done
[ "$IMG" -nt "$ELF" ] || { echo "stale $IMG — run x86_64-runner after the kernel build"; exit 1; }

rm -rf "$ONBOX_DIR"
mkdir -p "$ONBOX_DIR"
if [ -f "$LOG" ]; then cp "$LOG" "$LOG.previous"; fi
: > "$LOG"
"$SEMOS_BUILD" git-mirror-server --repo "$REPO" --bind 127.0.0.1 --port 9419 >/tmp/kernel-image-git-server.log 2>&1 &
SERVER=$!
"$SEMOS_BUILD" raw http-serve 8000 "$ROOT/out" "$(basename "$SOURCE")" >/tmp/kernel-image-http.log 2>&1 &
HTTP_PID=$!
sleep 1
cp "$QEMUR/share/OVMF/OVMF_VARS_4M.fd" "$OVMF_VARS"
rm -f /tmp/kimage.in /tmp/kimage.out
mkfifo /tmp/kimage.in /tmp/kimage.out
cat /tmp/kimage.out > "$LOG" &
CATPID=$!
setsid nohup "$QEMU" "${CPU_ARGS[@]}" -m 12288 \
  -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
  -drive if=pflash,format=raw,file="$OVMF_VARS" \
  -drive format=raw,file="$IMG" \
  -drive id=sysdisk,file="$ROOT/out/sysroot.img",if=none,format=raw \
  -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
  -netdev user,id=n0 -device e1000e,netdev=n0 \
  -object filter-dump,id=pcap,netdev=n0,file=/tmp/kernel-image-qemu.pcap \
  -d guest_errors -D /tmp/kernel-image-qemu-debug.log \
  -serial pipe:/tmp/kimage -display none -no-reboot \
  < /dev/null > /tmp/kernel-image-qemu.stderr 2>&1 &
QPID=$!

wait_for() {
  local pattern="$1" timeout="$2"
  for second in $(seq 1 "$timeout"); do
    grep -aEq "$pattern" "$LOG" 2>/dev/null && return 0
    if grep -aEq '(^|sem-sh\$ )KERNEL_IMAGE_(BUILD|LINK|GIT)_FAIL|SOURCE_IMPORT_FAIL|RUNTIME_IMPORT_FAIL|CHECKPOINT_IMPORT_FAIL|BUILD_TIMEOUT|LINK_TIMEOUT|KERNEL PANIC' "$LOG" 2>/dev/null; then
      return 1
    fi
    kill -0 "$QPID" 2>/dev/null || return 1
    if [ "$second" -gt 0 ] && [ "$(( second % 300 ))" -eq 0 ]; then
      echo "progress: $(grep -a '\[kernel-image-test\]\|\[aot_semos\]' "$LOG" | tail -1)"
    fi
    sleep 1
  done
  echo "missing $pattern in $LOG"
  return 1
}
fail() {
  echo "$1"
  tail -160 "$LOG"
  exit 1
}

wait_for 'sem-sh\$' 180 || fail 'shell did not start'
wait_for 'inputs verified; starting 79-crate build' 1800 || fail 'source or assembly runtime import failed'
wait_for '(^|sem-sh\$ )KERNEL_IMAGE_BUILD_PASS' 28800 || fail 'on-box 79-crate build failed'
wait_for '(^|sem-sh\$ )KERNEL_IMAGE_LINK_PASS' 3600 || fail 'on-box kernel link failed'
wait_for 'script complete' 14500 || fail 'kernel image export did not complete'

kill "$QPID" 2>/dev/null || true
wait "$QPID" 2>/dev/null || true
QPID=
kill "$CATPID" 2>/dev/null || true
wait "$CATPID" 2>/dev/null || true
CATPID=

git --git-dir="$REPO" cat-file -e master:semantic-os-x86_64-onbox || fail 'exported kernel is absent from SemOS Git'
git --git-dir="$REPO" archive master | tar -x -C "$ONBOX_DIR" || fail 'could not extract exported kernel'
if [ -n "${SEMOS_BUILD_TAG:-}" ]; then
  strings "$ONBOX_ELF" | grep -F "$SEMOS_BUILD_TAG" >/dev/null || fail 'exported kernel has a stale build tag'
fi
git --git-dir="$REPO" fsck --no-dangling || fail 'SemOS Git mirror failed fsck'
sha256sum "$SOURCE" "$RUNTIME" "$ONBOX_ELF"
(cd "$ROOT/x86_64-runner" && cargo run --release -- "$ONBOX_ELF") || fail 'could not package on-box kernel'
[ -f "$ONBOX_ELF.img" ] || fail 'packaged on-box image is missing'

cp "$QEMUR/share/OVMF/OVMF_VARS_4M.fd" /tmp/OVMF_VARS_KERNEL_IMAGE_ACCEPT.fd
rm -f /tmp/kernel-image-acceptance.log
timeout 90s "$QEMU" "${CPU_ARGS[@]}" -m 12288 \
  -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
  -drive if=pflash,format=raw,file=/tmp/OVMF_VARS_KERNEL_IMAGE_ACCEPT.fd \
  -drive format=raw,file="$ONBOX_ELF.img" \
  -drive id=sysdisk,file="$ROOT/out/sysroot.img",if=none,format=raw \
  -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
  -d guest_errors -D /tmp/kernel-image-acceptance-debug.log \
  -serial file:/tmp/kernel-image-acceptance.log -display none -no-reboot \
  >/tmp/kernel-image-acceptance.stderr 2>&1
RC=$?
[ "$RC" -eq 0 ] || [ "$RC" -eq 124 ] || fail "acceptance QEMU exited with $RC"
grep -a 'sem-sh\$' /tmp/kernel-image-acceptance.log >/dev/null || {
  tail -160 /tmp/kernel-image-acceptance.log
  fail 'on-box kernel did not reach sem-sh'
}
if grep -a 'KERNEL PANIC' /tmp/kernel-image-acceptance.log >/dev/null; then
  tail -160 /tmp/kernel-image-acceptance.log
  fail 'on-box kernel panicked during acceptance boot'
fi

echo "on-box ELF: $ONBOX_ELF"
echo "acceptance log: /tmp/kernel-image-acceptance.log"
echo "elapsed: $(( $(date +%s) - START )) seconds"
echo 'VERDICT: PASS'

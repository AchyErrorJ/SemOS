#!/usr/bin/env bash
# Compile semos-srbl into an rlib on SemOS, then link and run a consumer.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMG="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img"
DISK="$ROOT/out/rlib-test-disk.img"
QEMUR="$HOME/qemu-root/usr"
QEMU="$QEMUR/bin/qemu-system-x86_64"
OVMF_CODE="$QEMUR/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS=/tmp/OVMF_VARS_RLIB.fd
LOG=/tmp/rlib-boot.log
REPO=/tmp/semos-rlib-mirror.git
SEMOS_BUILD="$ROOT/tools/semos-build/semos-build"
CPU_ARGS=(-cpu max)
if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then CPU_ARGS=(-enable-kvm -cpu host); fi
rustc --edition=2021 -o "$SEMOS_BUILD" "$ROOT/tools/semos-build/src/main.rs"
for file in "$IMG" "$ROOT/out/sysroot.img" "$OVMF_CODE"; do
  [ -f "$file" ] || { echo "missing $file"; exit 1; }
done
rm -f "$DISK"
"$SEMOS_BUILD" make-rebuild-disk "$DISK" || exit 1
rm -rf "$REPO"
"$SEMOS_BUILD" git-mirror-server --repo "$REPO" --bind 127.0.0.1 --port 9419 >/tmp/rlib-git-server.log 2>&1 &
SERVER=$!
sleep 1
rm -f "$LOG" /tmp/rlib.in /tmp/rlib.out
cp "$QEMUR/share/OVMF/OVMF_VARS_4M.fd" "$OVMF_VARS"
mkfifo /tmp/rlib.in /tmp/rlib.out
cat /tmp/rlib.out > "$LOG" &
CATPID=$!
setsid nohup "$QEMU" "${CPU_ARGS[@]}" -m 2048 \
  -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
  -drive if=pflash,format=raw,file="$OVMF_VARS" \
  -drive format=raw,file="$IMG" \
  -drive id=sysdisk,file="$ROOT/out/sysroot.img",if=none,format=raw \
  -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
  -drive if=virtio,format=raw,file="$DISK" \
  -netdev user,id=n0 -device e1000e,netdev=n0 \
  -serial pipe:/tmp/rlib -display none -no-reboot \
  < /dev/null > /dev/null 2>&1 &
QPID=$!
cleanup() { kill "$QPID" "$CATPID" "$SERVER" 2>/dev/null || true; }
trap cleanup EXIT
host_export() {
  if git --git-dir="$REPO" cat-file -e master:libsemos_srbl.rlib 2>/dev/null; then
    git --git-dir="$REPO" cat-file -p master:libsemos_srbl.rlib > /tmp/semos_srbl-onbox.rlib || return 0
    git --git-dir="$REPO" fsck --no-dangling || return 0
    ar t /tmp/semos_srbl-onbox.rlib || return 0
  fi
}
wait_for() {
  for _ in $(seq 1 "$2"); do
    grep -aq "$1" "$LOG" 2>/dev/null && return 0
    kill -0 "$QPID" 2>/dev/null || return 1
    sleep 1
  done
  echo "missing $1 in $LOG"
  return 1
}
fail() { echo "$1"; host_export; tail -100 "$LOG"; exit 1; }
wait_for 'rlib write OK' 180 || fail 'on-box rlib emission failed'
wait_for 'rlib smoke: PASS' 720 || fail 'rlib consumer failed'
wait_for 'script complete' 30 || fail 'rlib test did not complete'
grep -a 'rlib\|aot_semos' "$LOG" | tail -30
host_export
echo 'VERDICT: PASS'

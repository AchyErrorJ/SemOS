#!/usr/bin/env bash
# Verified HTTP source import followed by a real on-box Git commit.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMG="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img"
DISK="$ROOT/out/source-test-disk.img"
ARCHIVE="$ROOT/out/semos-kernel-source.tar"
QEMUR="$HOME/qemu-root/usr"
QEMU="$QEMUR/bin/qemu-system-x86_64"
OVMF_CODE="$QEMUR/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS=/tmp/OVMF_VARS_SOURCE.fd
LOG=/tmp/source-boot.log
SEMOS_BUILD="$ROOT/tools/semos-build/semos-build"
CPU_ARGS=(-cpu max)
if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then CPU_ARGS=(-enable-kvm -cpu host); fi

cleanup() {
  [ -n "${QPID:-}" ] && kill "$QPID" 2>/dev/null || true
  [ -n "${CATPID:-}" ] && kill "$CATPID" 2>/dev/null || true
  [ -n "${HTTP_PID:-}" ] && kill "$HTTP_PID" 2>/dev/null || true
}
trap cleanup EXIT

for file in "$IMG" "$ROOT/out/sysroot.img" "$OVMF_CODE"; do
  [ -f "$file" ] || { echo "missing $file"; exit 1; }
done
rustc --edition=2021 -o "$SEMOS_BUILD" "$ROOT/tools/semos-build/src/main.rs"
bash "$ROOT/tools/make-source-archive.sh" "$ARCHIVE" || exit 1
HASH=$(sha256sum "$ARCHIVE" | cut -c1-16)
rm -f "$DISK" "$LOG"
"$SEMOS_BUILD" make-rebuild-disk "$DISK" || exit 1
"$SEMOS_BUILD" raw http-serve 8000 "$ROOT/out" "$(basename "$ARCHIVE")" >/tmp/source-http.log 2>&1 &
HTTP_PID=$!
sleep 1
cp "$QEMUR/share/OVMF/OVMF_VARS_4M.fd" "$OVMF_VARS"
rm -f /tmp/src.in /tmp/src.out
mkfifo /tmp/src.in /tmp/src.out
cat /tmp/src.out > "$LOG" &
CATPID=$!
setsid nohup "$QEMU" "${CPU_ARGS[@]}" -m 2048 \
  -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
  -drive if=pflash,format=raw,file="$OVMF_VARS" \
  -drive format=raw,file="$IMG" \
  -drive id=sysdisk,file="$ROOT/out/sysroot.img",if=none,format=raw \
  -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
  -drive if=virtio,format=raw,file="$DISK" \
  -netdev user,id=n0 -device e1000e,netdev=n0 \
  -object filter-dump,id=pcap,netdev=n0,file=/tmp/source-qemu.pcap \
  -serial pipe:/tmp/src -display none -no-reboot \
  < /dev/null > /dev/null 2>&1 &
QPID=$!

wait_for() {
  local pattern="$1" timeout="$2"
  for _ in $(seq 1 "$timeout"); do
    grep -aq "$pattern" "$LOG" 2>/dev/null && return 0
    kill -0 "$QPID" 2>/dev/null || return 1
    sleep 1
  done
  echo "missing $pattern in $LOG"
  return 1
}
fail() {
  echo "$1"
  tail -100 "$LOG"
  exit 1
}

wait_for 'sem-sh\$' 120 || fail 'shell did not start'
wait_for 'SHA-256 verified' 300 || fail 'source import failed'
wait_for 'initialized SemOS Git repository in /src/.git' 120 || fail 'repository init failed'
wait_for '[0-9a-f]\{40\} initial on-box source import' 200 || fail 'on-box source commit failed'
wait_for 'pub mod sha256' 60 || fail 'imported source is not readable'
wait_for 'script complete' 30 || fail 'source test did not complete'
grep -a 'source:\|initial on-box source import\|pub mod sha256' "$LOG" | tail -20
echo 'VERDICT: PASS'

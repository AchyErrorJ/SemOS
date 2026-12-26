#!/usr/bin/env bash
# Cursor-editing acceptance: mid-line insert, backspace, history, and physical
# framebuffer cursor movement through the same input path as the keyboard.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMG="${SEMOS_QEMU_IMAGE:-$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img}"
DISK="$ROOT/out/shell-edit-test-disk.img"
QEMUR="$HOME/qemu-root/usr"
QEMU="$QEMUR/bin/qemu-system-x86_64"
OVMF_CODE="$QEMUR/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS=/tmp/OVMF_VARS_SHELL_EDIT.fd
SEMOS_BUILD="$ROOT/tools/semos-build/semos-build"
CPU_ARGS=(-cpu max)
if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then CPU_ARGS=(-enable-kvm -cpu host); fi
rustc --edition=2021 -o "$SEMOS_BUILD" "$ROOT/tools/semos-build/src/main.rs"

for f in "$IMG" "$ROOT/out/sysroot.img" "$OVMF_CODE"; do
  [ -f "$f" ] || { echo "missing $f"; exit 1; }
done
rm -f "$DISK" /tmp/se-boot.log
"$SEMOS_BUILD" make-rebuild-disk "$DISK" || exit 1
cp "$QEMUR/share/OVMF/OVMF_VARS_4M.fd" "$OVMF_VARS"
rm -f /tmp/se.in /tmp/se.out
mkfifo /tmp/se.in /tmp/se.out
cat /tmp/se.out > /tmp/se-boot.log &
catpid=$!
setsid nohup "$QEMU" "${CPU_ARGS[@]}" -m 2048 \
  -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
  -drive if=pflash,format=raw,file="$OVMF_VARS" \
  -drive format=raw,file="$IMG" \
  -drive id=sysdisk,file="$ROOT/out/sysroot.img",if=none,format=raw \
  -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
  -drive if=virtio,format=raw,file="$DISK" \
  -serial pipe:/tmp/se -display none -no-reboot \
  < /dev/null > /dev/null 2>&1 &
qpid=$!
seen=1
for _ in $(seq 1 120); do
  if grep -aq 'script complete' /tmp/se-boot.log 2>/dev/null; then seen=0; break; fi
  kill -0 "$qpid" 2>/dev/null || break
  sleep 1
done
sleep 2
kill "$qpid" "$catpid" 2>/dev/null
wait "$qpid" 2>/dev/null
[ "$seen" -eq 0 ] || { echo 'edit test did not complete'; tail -60 /tmp/se-boot.log; exit 1; }
grep -aq 'cursor_moved=true' /tmp/se-boot.log || { echo 'physical cursor did not move'; exit 1; }
grep -aq '^abc' /tmp/se-boot.log || { echo 'mid-line insertion failed'; exit 1; }
grep -aq '^bc' /tmp/se-boot.log || { echo 'mid-line backspace/history failed'; exit 1; }
grep -a 'shell-edit-test\|^abc\|^bc' /tmp/se-boot.log
echo 'VERDICT: PASS'

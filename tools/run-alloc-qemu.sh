#!/usr/bin/env bash
# On-box liballoc acceptance: semos-rustc compiles Vec/Box code against the
# disk sysroot and the generated Ring-3 ELF allocates and exits successfully.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SEMOS_BUILD="$ROOT/tools/semos-build/semos-build"
mkdir -p "$(dirname "$SEMOS_BUILD")"
rustc --edition=2021 -o "$SEMOS_BUILD" "$ROOT/tools/semos-build/src/main.rs" || exit 1
IMG="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img"
DISK="$ROOT/out/alloc-test-disk.img"
QEMUR="$HOME/qemu-root/usr"
QEMU="$QEMUR/bin/qemu-system-x86_64"
OVMF_CODE="$QEMUR/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS=/tmp/OVMF_VARS_ALLOC.fd
CPU_ARGS=(-cpu max)
if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then CPU_ARGS=(-enable-kvm -cpu host); fi
for f in "$IMG" "$ROOT/out/sysroot.img" "$OVMF_CODE"; do
  [ -f "$f" ] || { echo "missing $f"; exit 1; }
done
rm -f "$DISK" /tmp/al-boot.log
"$SEMOS_BUILD" make-rebuild-disk "$DISK" || exit 1
cp "$QEMUR/share/OVMF/OVMF_VARS_4M.fd" "$OVMF_VARS"
rm -f /tmp/al.in /tmp/al.out
mkfifo /tmp/al.in /tmp/al.out
cat /tmp/al.out > /tmp/al-boot.log &
catpid=$!
setsid nohup "$QEMU" "${CPU_ARGS[@]}" -m 2048 \
  -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
  -drive if=pflash,format=raw,file="$OVMF_VARS" \
  -drive format=raw,file="$IMG" \
  -drive id=sysdisk,file="$ROOT/out/sysroot.img",if=none,format=raw \
  -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
  -drive if=virtio,format=raw,file="$DISK" \
  -serial pipe:/tmp/al -display none -no-reboot \
  < /dev/null > /dev/null 2>&1 &
qpid=$!
seen=1
for _ in $(seq 1 360); do
  if grep -aq 'script complete' /tmp/al-boot.log 2>/dev/null; then seen=0; break; fi
  kill -0 "$qpid" 2>/dev/null || break
  sleep 1
done
sleep 2
kill "$qpid" "$catpid" 2>/dev/null
wait "$qpid" 2>/dev/null
[ "$seen" -eq 0 ] || { echo 'alloc test did not complete'; tail -80 /tmp/al-boot.log; exit 1; }
grep -aq 'alloc smoke: PASS' /tmp/al-boot.log || { echo 'alloc smoke failed'; tail -80 /tmp/al-boot.log; exit 1; }
grep -a 'sysroot.*alloc\|alloc smoke\|alloc-test\|aot_semos' /tmp/al-boot.log | tail -30
echo 'VERDICT: PASS'

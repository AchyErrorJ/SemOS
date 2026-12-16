#!/bin/bash
# DEMO 110 harness (media generator): boot, install+run chime/pixels,
# hard kill, then extract+validate the media from the SemFS journal.
set -u
ROOT=/tmp/SemOS-main
IMG="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img"
SYSIMG="$ROOT/out/sysroot.img"
DISK="$ROOT/out/media-semfs.img"
QEMUR="$HOME/qemu-root/usr"
export LD_LIBRARY_PATH="$QEMUR/lib/x86_64-linux-gnu:$HOME/qemu-root/lib/x86_64-linux-gnu"
QEMU="$QEMUR/bin/qemu-system-x86_64"
OVMF_CODE="$HOME/qemu-root/usr/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS=/tmp/OVMF_VARS_MEDIA.fd

[ -f "$IMG" ] || { echo "missing $IMG"; exit 1; }
[ -f "$SYSIMG" ] || { echo "missing $SYSIMG"; exit 1; }

echo "fresh mirror+journal disk"
rm -f "$DISK"
python3 "$ROOT/tools/make-registry-image.py" "$DISK" || exit 1

cp "$HOME/qemu-root/usr/share/OVMF/OVMF_VARS_4M.fd" "$OVMF_VARS"
rm -f /tmp/media.in /tmp/media.out /tmp/media-boot1.log
mkfifo /tmp/media.in /tmp/media.out
cat /tmp/media.out > /tmp/media-boot1.log &
CATPID=$!
setsid nohup "$QEMU" -cpu max -m 2048 \
  -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
  -drive if=pflash,format=raw,file="$OVMF_VARS" \
  -drive format=raw,file="$IMG" \
  -drive id=sysdisk,file="$SYSIMG",if=none,format=raw \
  -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
  -drive if=virtio,format=raw,file="$DISK" \
  -serial pipe:/tmp/media -display none -no-reboot \
  < /dev/null > /dev/null 2>&1 &
QPID=$!
seen=1 gate_count=0
for i in $(seq 1 600); do
  n=$(grep -ac "Install /apps/" /tmp/media-boot1.log 2>/dev/null || true); n=${n:-0}
  if [ "$n" -gt "$gate_count" ]; then
    echo "  (approval gate seen — answering 'y' over serial)"
    printf 'y' > /tmp/media.in
    gate_count=$n
  fi
  if grep -aq 'media-test\] media generated' /tmp/media-boot1.log 2>/dev/null; then seen=0; break; fi
  if ! kill -0 $QPID 2>/dev/null; then echo "qemu exited early"; break; fi
  sleep 2
done
sleep 3
kill $QPID $CATPID 2>/dev/null  # HARD KILL — the point is journal recovery
wait $QPID 2>/dev/null
[ $seen -eq 0 ] || { echo "boot1 TIMEOUT"; grep -a "DEMO\|media-test\|semos-pkg" /tmp/media-boot1.log | tail -20; exit 1; }

echo "===== host: extract + validate media from SemFS journal ====="
python3 /mnt/agents/output/semfs-extract.py "$DISK" || exit 1

echo
grep -a 'DEMO 89\] PASS: semos install\|chime: wrote\|pixels: wrote' /tmp/media-boot1.log
echo "VERDICT: PASS"

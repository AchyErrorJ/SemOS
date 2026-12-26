#!/bin/bash
# Bare-metal-persistence spot check (SemFS journal + SRBL on usb0).
#
# Boots the kernel with NO virtio-blk disk — usb0 is the only persistence
# candidate, exactly like the T540 — with the registry image on a
# qemu-xhci usb-storage stick:
#   boot 1: usb0 has SEMREG01 -> journal mounts and FORMATS fresh
#           (exercises SCSI WRITE(10) via the superblock write); kernel
#           seeds then journal write-through onto the stick. HARD KILL.
#   host:   verify the journal superblock landed at LBA 8192.
#   boot 2: same stick -> journal MOUNTS and replays the seeds
#           (write-path persistence proof). HARD KILL.
#   boot 3: a zero-filled (non-SemOS) stick -> journal must stay RAM-only
#           and the stick must remain byte-identical (FAT-stick guard).
set -u
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMG="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img"
SYSIMG="$ROOT/out/sysroot.img"
QEMU=qemu-system-x86_64
OVMF_CODE=/usr/share/OVMF/OVMF_CODE_4M.fd
OVMF_VARS=/tmp/OVMF_VARS_USBJOURNAL.fd
STICK=/tmp/usbjournal-stick.img
FATSTICK=/tmp/usbjournal-fat.img
SEMOS_BUILD="$ROOT/tools/semos-build/semos-build"

[ -f "$IMG" ] || { echo "missing $IMG — build + wrap first:"; echo "  (cd kernel-x86_64 && cargo build --release) && (cd x86_64-runner && cargo run --release)"; exit 1; }
[ -f "$SYSIMG" ] || { echo "missing $SYSIMG"; exit 1; }
rustc --edition=2021 -o "$SEMOS_BUILD" "$ROOT/tools/semos-build/src/main.rs"

echo "SemOS-media stick"
rm -f "$STICK"
"$SEMOS_BUILD" make-registry-image "$STICK" || exit 1
echo "non-SemOS (zeroed) stick"
rm -f "$FATSTICK"
dd if=/dev/zero of="$FATSTICK" bs=1M count=32 status=none

boot() { # $1=stick $2=logfile $3=success-regex
  cp /usr/share/OVMF/OVMF_VARS_4M.fd "$OVMF_VARS"
  rm -f /tmp/uj.in /tmp/uj.out "$2"
  mkfifo /tmp/uj.in /tmp/uj.out
  cat /tmp/uj.out > "$2" &
  local catpid=$!
  setsid nohup "$QEMU" -cpu max -m 2048 \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
    -drive if=pflash,format=raw,file="$OVMF_VARS" \
    -drive format=raw,file="$IMG" \
    -drive id=sysdisk,file="$SYSIMG",if=none,format=raw \
    -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
    -device qemu-xhci,id=xhci \
    -drive if=none,id=stick,file="$1",format=raw \
    -device usb-storage,drive=stick,bus=xhci.0 \
    -serial pipe:/tmp/uj -display none -no-reboot \
    < /dev/null > /dev/null 2>&1 &
  local qpid=$!
  local seen=1
  for i in $(seq 1 240); do
    if grep -aqE "$3" "$2" 2>/dev/null; then seen=0; break; fi
    if ! kill -0 $qpid 2>/dev/null; then echo "qemu exited early"; break; fi
    sleep 2
  done
  sleep 3
  kill $qpid $catpid 2>/dev/null  # HARD KILL
  wait $qpid 2>/dev/null
  return $seen
}

echo "===== boot 1: SemOS stick, no virtio — journal formats on usb0 ====="
boot "$STICK" /tmp/usbjournal-boot1.log 'SemFS journal: (fresh disk formatted|mounted)' \
  && echo "boot1 OK" || { echo "boot1 TIMEOUT/FAIL"; grep -a "usb0\|SemFS journal\|Path namespace" /tmp/usbjournal-boot1.log | tail -15; exit 1; }

echo "===== host: journal superblock present at LBA 8192? ====="
sb=$(dd if="$STICK" bs=512 skip=8192 count=1 2>/dev/null | xxd | head -2)
echo "$sb"
echo "$sb" | grep -q '0000  0000  0000  0000  0000  0000  0000  0000' \
  && { echo "FAIL: LBA 8192 still zero — journal never wrote the stick"; exit 1; }

echo "===== boot 2: same stick — journal mounts + replays from usb0 ====="
boot "$STICK" /tmp/usbjournal-boot2.log 'SemFS journal: mounted, replayed [1-9][0-9]* record' \
  && echo "boot2 OK" || { echo "boot2 TIMEOUT/FAIL"; grep -a "usb0\|SemFS journal\|Path namespace" /tmp/usbjournal-boot2.log | tail -15; exit 1; }

echo "===== boot 3: zeroed stick — RAM-only, stick untouched ====="
sha_before=$(sha256sum "$FATSTICK" | cut -d' ' -f1)
boot "$FATSTICK" /tmp/usbjournal-boot3.log 'SemFS journal: usb0 is not SemOS media' \
  && echo "boot3 OK" || { echo "boot3 TIMEOUT/FAIL"; grep -a "usb0\|SemFS journal" /tmp/usbjournal-boot3.log | tail -15; exit 1; }
sha_after=$(sha256sum "$FATSTICK" | cut -d' ' -f1)
[ "$sha_before" = "$sha_after" ] \
  && echo "zeroed stick unchanged" \
  || { echo "FAIL: zeroed stick was written"; exit 1; }

echo
echo "--- guest beats ---"
grep -a '\[usb0\]\|SemFS journal\|Path namespace' /tmp/usbjournal-boot1.log /tmp/usbjournal-boot2.log /tmp/usbjournal-boot3.log
echo
echo "VERDICT: PASS"

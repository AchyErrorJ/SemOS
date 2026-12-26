#!/bin/bash
# log-flush repro: boot SemOS with a genuine mkfs.vfat superfloppy
# (label SEMOS_LOG, preallocated LOG.TXT) as virtio0, type `log flush`
# at the sem-sh prompt, then read LOG.TXT back from the image on the host.
set -u
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SEMOS_BUILD="$ROOT/tools/semos-build/semos-build"
mkdir -p "$(dirname "$SEMOS_BUILD")"
rustc --edition=2021 -o "$SEMOS_BUILD" "$ROOT/tools/semos-build/src/main.rs" || exit 1
IMG="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img"
SYSIMG="$ROOT/out/sysroot.img"
SUP="${SUP:-/tmp/sup.img}"
QEMU=qemu-system-x86_64
OVMF_CODE=/usr/share/OVMF/OVMF_CODE_4M.fd
OVMF_VARS=/tmp/OVMF_VARS_LOGFLUSH.fd
LOG=/tmp/logflush.log

[ -f "$IMG" ] || { echo "missing $IMG"; exit 1; }
[ -f "$SYSIMG" ] || { echo "missing $SYSIMG"; exit 1; }
[ -f "$SUP" ] || { echo "missing $SUP"; exit 1; }

cp /usr/share/OVMF/OVMF_VARS_4M.fd "$OVMF_VARS"
rm -f /tmp/lf.in /tmp/lf.out "$LOG"
mkfifo /tmp/lf.in /tmp/lf.out
cat /tmp/lf.out > "$LOG" &
CATPID=$!
setsid nohup "$QEMU" -cpu max -m 2048 \
  -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
  -drive if=pflash,format=raw,file="$OVMF_VARS" \
  -drive format=raw,file="$IMG" \
  -drive id=sysdisk,file="$SYSIMG",if=none,format=raw \
  -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
  -drive if=virtio,format=raw,file="$SUP" \
  -serial pipe:/tmp/lf -display none -no-reboot \
  -monitor unix:/tmp/lf-mon.sock,server,nowait \
  < /dev/null > /dev/null 2>&1 &
QPID=$!

# Wait for the sem-sh prompt.
seen=1
for i in $(seq 1 300); do
  if grep -aq 'sem-sh\$ ' "$LOG" 2>/dev/null; then seen=0; break; fi
  if ! kill -0 $QPID 2>/dev/null; then echo "qemu exited early"; break; fi
  sleep 2
done
if [ $seen -ne 0 ]; then
  echo "no sem-sh prompt; last log lines:"
  tail -20 "$LOG"; kill $QPID $CATPID 2>/dev/null; exit 1
fi
echo "sem-sh prompt seen — sending 'log flush' via monitor sendkey"
# The shell reads the (emulated PS/2) keyboard, not serial — QEMU's
# HMP sendkey injects keystrokes the same way on-metal typing does.
"$SEMOS_BUILD" raw qemu-sendkeys /tmp/lf-mon.sock l o g spc f l u s h ret

seen=1
for i in $(seq 1 90); do
  if grep -aq 'log: ' "$LOG" 2>/dev/null; then seen=0; break; fi
  if ! kill -0 $QPID 2>/dev/null; then echo "qemu exited early"; break; fi
  sleep 2
done
sleep 2
kill $QPID $CATPID 2>/dev/null
wait $QPID 2>/dev/null

echo
echo "--- guest output ---"
grep -a 'log-flush\|log:\|SemFS journal' "$LOG" | head -10
echo
echo "--- LOG.TXT header on disk (host readback) ---"
"$SEMOS_BUILD" raw fat-read-log "$SUP"
echo
grep -aq 'log: flushed' "$LOG" && echo "VERDICT: PASS" || echo "VERDICT: FAIL"

#!/bin/bash
# demos-repro harness: one boot of a `--features demos-repro-test` kernel.
# Repro of the on-hardware report (2026-10-06): `selfdev 80` appeared to
# chain into the full demo suite, which then wedged at DEMO 8 (three lines
# and a hang). The feeder types the user's exact sequence (echo, selfdev 80,
# a 240s quiet window with a marker, then `demos`) and the DEMO 8 TRACE
# prints in legacy_demos.rs show how far the suite gets before wedging.
# Uses the system QEMU + OVMF (same as run-tuistress-qemu.sh).
set -u
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMG="$ROOT/kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img"
SYSIMG="$ROOT/out/sysroot.img"
QEMU=qemu-system-x86_64
OVMF_CODE=/usr/share/OVMF/OVMF_CODE_4M.fd
OVMF_VARS=/tmp/OVMF_VARS_DEMOSREPRO.fd
LOG=/tmp/demosrepro.log

[ -f "$IMG" ] || { echo "missing $IMG — build + wrap first:"; echo "  (cd kernel-x86_64 && cargo build --release --features demos-repro-test) && (cd x86_64-runner && cargo run --release)"; exit 1; }
[ -f "$SYSIMG" ] || { echo "missing $SYSIMG"; exit 1; }

cp /usr/share/OVMF/OVMF_VARS_4M.fd "$OVMF_VARS"
rm -f /tmp/demosrepro.in /tmp/demosrepro.out "$LOG"
mkfifo /tmp/demosrepro.in /tmp/demosrepro.out
cat /tmp/demosrepro.out > "$LOG" &
CATPID=$!
setsid nohup "$QEMU" -cpu max -m 2048 \
  -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" \
  -drive if=pflash,format=raw,file="$OVMF_VARS" \
  -drive format=raw,file="$IMG" \
  -drive id=sysdisk,file="$SYSIMG",if=none,format=raw \
  -device ich9-ahci,id=ahci -device ide-hd,drive=sysdisk,bus=ahci.0 \
  -serial pipe:/tmp/demosrepro -display none -no-reboot \
  < /dev/null > /dev/null 2>&1 &
QPID=$!

# The feeder takes ~250s before it even types `demos`; the suite then has to
# reach DEMO 8's engine evaluate. Poll for the decisive lines (not the early
# TRACE breadcrumbs, which now print before the probe).
seen=1
for i in $(seq 1 210); do
  if grep -aqE 'DEMO 8\] Admin access result|\[demos\] DENIED|DEMO 8\] TRACE: registry LOCKED' "$LOG" 2>/dev/null; then seen=0; break; fi
  if ! kill -0 $QPID 2>/dev/null; then echo "qemu exited early"; break; fi
  sleep 2
done
# Give the wedge (or the rest of DEMO 8) a moment to make itself obvious.
sleep 10
kill $QPID $CATPID 2>/dev/null
wait $QPID 2>/dev/null

echo
grep -aE 'REPRO_ALIVE|demos-repro-test|LLM CONTEXT|DEMO 8|\[demos\]' "$LOG" | tail -40 || tail -30 "$LOG"
echo
if grep -aq '\[demos\] DENIED' "$LOG"; then
  echo "VERDICT: DENIED — console gate fired (caller was not the console)"
elif grep -aq 'DEMO 8\] TRACE: registry LOCKED' "$LOG"; then
  echo "VERDICT: WEDGE — registry still locked at the probe"
elif grep -aq 'DEMO 8] Admin access result' "$LOG"; then
  echo "VERDICT: PASS — suite reached past the wedge point"
else
  echo "VERDICT: INCOMPLETE — DEMO 8 never reached"
fi
